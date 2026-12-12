import * as path from "node:path";
import {
	Agent,
	type AgentEvent,
	type AgentMessage,
	type AgentOptions,
	type AgentTelemetryConfig,
	type AgentTool,
	type AgentToolResult,
	AppendOnlyContextManager,
	filterProviderReplayMessages,
	resolveTelemetry,
	type StreamFn,
	type ThinkingLevel,
} from "@oh-my-pi/pi-agent-core";
import type {
	AssistantMessageEventStream,
	Context,
	CredentialDisabledEvent,
	Message,
	Model,
	ModelUsageHealth,
	ProviderSessionState,
	ServiceTier,
	ServiceTierByFamily,
	SimpleStreamOptions,
	TextContent,
} from "@oh-my-pi/pi-ai";
import { getCustomApi } from "@oh-my-pi/pi-ai/api-registry";
import { resolveApiKeyOnce, withRequestServiceTier } from "@oh-my-pi/pi-ai/auth-retry";
import type { Dialect } from "@oh-my-pi/pi-ai/dialect";
import { isJudgmentApi } from "@oh-my-pi/pi-ai/judgment";
import { getProviderHooks } from "@oh-my-pi/pi-ai/provider-hooks";
import { anthropicHostRunsTool } from "@oh-my-pi/pi-ai/providers/anthropic";
import { withCredentialRedaction } from "@oh-my-pi/pi-ai/providers/transform-messages";
import { sendsImageInputOnWire } from "@oh-my-pi/pi-ai/providers/vision-guard";
import { serviceTierFamily } from "@oh-my-pi/pi-ai/types";
import { syncOpenAIResponsesHistoryTexts } from "@oh-my-pi/pi-ai/utils";
import { FALLBACK_DIALECT, preferredDialect } from "@oh-my-pi/pi-catalog/identity";
import { $env, discoversFromDisk, isInteractiveHost } from "@oh-my-pi/pi-utils/env";
import { getAgentDir, getModelDbPath, getProjectDir } from "@oh-my-pi/pi-utils/dirs";
import * as logger from "@oh-my-pi/pi-utils/logger";
import * as postmortem from "@oh-my-pi/pi-utils/postmortem";
import * as prompt from "@oh-my-pi/pi-utils/prompt";
import { Snowflake } from "@oh-my-pi/pi-utils/snowflake";
import { INTENT_FIELD } from "@oh-my-pi/pi-wire";
import { AsyncJobManager, type AsyncJobManagerApi } from "./async";
import { loadCapability, reset as resetCapabilities } from "./capability";
import {
	MAIN_AGENT_RULE_NAME,
	type Rule,
	ruleCapability,
	setActiveRules,
	SUB_AGENT_RULE_NAME,
} from "./capability/rule";
import { bucketRules } from "./capability/rule-buckets";
import type { EffectiveExtensionRoots } from "./capability/types";
import { type OAuthAccountPools, SessionAccountPoolScope } from "./config/account-pools";
import { shouldEnableAppendOnlyContext } from "./config/append-only-context-mode";
import { shouldInlineToolDescriptors } from "./config/inline-tool-descriptors-mode";
import { type HydrateStartupModelCaches, isAuthenticated, kNoAuth, ModelRegistry } from "./config/model-registry";
import {
	disabledProviderIds,
	formatModelString,
	formatModelStringWithRouting,
	getModelMatchPreferences,
	getStartupModelRoleSelector,
	modelSelectorProviderHint,
	parseModelPattern,
	pickDefaultAvailableModel,
	providerModelHint,
	resolveAllowedModels,
	resolveCliModel,
	resolveConfiguredModelPatterns,
	type ResolvedModelRoleValue,
	resolveModelRoleValue,
	resolveSessionModelSelector,
	sessionModelDiscoveryProviders,
	tryResolveStartupModelRole,
} from "./config/model-resolver";
import { formatModelSelectorValue, parseModelString } from "./config/model-selector";
import { loadPromptTemplates as loadPromptTemplatesInternal, type PromptTemplate } from "./config/prompt-templates";
import { bindEffects, combine } from "./config/registry";
import {
	MODEL_SPEED_TIERS,
	type ModelSpeed,
	realizesServiceTierSetting,
	serviceTierSettingToTier,
} from "./config/service-tier";
import { Settings } from "./config/settings";
import "./discovery";
import { initializeWithSettings } from "./discovery";
import { setInvocationConfiguredExtensions, withOmpExtensionRootScope } from "./discovery/omp-extension-roots";
import type { EditMode } from "./tools/details/edit";
import { discoverCustomToolPaths, loadCustomTools, type ToolPathWithSource } from "./extensibility/custom-tools";
import type {
	CustomTool,
	CustomToolContext,
	CustomToolSessionEvent,
	LoadedCustomTool,
} from "./extensibility/custom-tools/types";
import {
	bindPreparedExtensions,
	discoverAndLoadExtensions,
	discoverExtensionPaths,
	EXTENSION_HANDLER_TIMEOUT_MS,
	type ExtensionAgentIdentity,
	type Extension,
	type ExtensionContext,
	type ExtensionFactory,
	ExtensionRunner,
	ExtensionToolWrapper,
	type ExtensionUIContext,
	extensionToolSourceInfo,
	type LoadExtensionsResult,
	loadExtensionFromFactory,
	loadExtensions,
	type PreparedExtension,
	type RegisteredTool,
	type ToolDefinition,
	wrapRegisteredTools,
} from "./extensibility/extensions";
import type { LoadedCustomCommand } from "./extensibility/extensions/get-commands-handler";
import type { UserWaitTracker } from "./extensibility/extensions/user-wait";
import { formatExtensionLoadNotifications } from "./extensibility/extensions/load-errors";
import {
	discoverSessionExtensionPaths,
	type ExtensionDiscoveryOptions,
	loadSessionExtensions,
} from "./extensibility/extensions/session-discovery";
import { recordStartupVerdicts } from "./extensibility/extensions/startup-deferral";
import {
	createSkillDescriptionCompressor,
	openSessionSkillDescriptionStore,
	type SkillDescriptionStore,
	sharedSkillDescriptionStore,
} from "./extensibility/skill-descriptions";
import { resolvePath } from "./extensibility/utils";
import {
	type LoadSkillsOptions,
	loadSkills as loadSkillsInternal,
	type Skill,
	type SkillWarning,
	setActiveSkills,
} from "./extensibility/skills";
import { type FileSlashCommand, loadSlashCommands as loadSlashCommandsInternal } from "./extensibility/slash-commands";
import { LocalProtocolHandler, type LocalProtocolOptions, outRepliesActive } from "./internal-urls";
import { holdSharedMcp } from "./mcp/host/access";
import {
	deduplicateMCPToolsByName,
	discoverAndLoadMCPTools,
	getMCPToolOriginKey,
	type MCPLoadResult,
	MCPManager,
	type MCPManagerApi,
	type MCPToolScope,
	type MCPToolsLoadResult,
	reconnectMCPServers,
	resolveMCPTransformContext,
	shouldFilterBrowserMCPForPrelude,
} from "./mcp";
import { elicitHandler } from "./mcp/elicitation";
import { parseMCPToolName } from "./tools/details/mcp";
import { mapPromptArguments } from "./mcp/prompt-args";
import { MCP_CONNECTION_STATUS_EVENT_CHANNEL, type McpConnectionStatusEvent } from "./mcp/startup-events";
import { resolveMCPToolAlias } from "./mcp/tool-bridge";
import mcpToolCommandGuidanceTemplate from "./prompts/system/mcp-tool-command-guidance.md" with { type: "text" };
import { AgentIdOwnedError, AgentLifecycleManager, freeAgentIdForSpawn } from "./registry/agent-lifecycle";
import {
	type AgentKind,
	type AgentRef,
	AgentRegistry,
	type AgentRegistryApi,
	MAIN_AGENT_ID,
} from "./registry/agent-registry";
import {
	deobfuscateToolArguments,
	type NamedSecretEntry,
	obfuscateMessages,
	obfuscateProviderContext,
	obfuscateToolResult,
	obfuscateToolArguments,
	type SecretObfuscator,
} from "./secrets";
import {
	AgentSession,
	type InitialRetryFallbackState,
	MCP_DISCOVERY_TURN_WAIT_MS,
	type PlanYolo,
	type Prewalk,
} from "./session/agent-session";
import type { AgentSessionDisposeOptions } from "./session/agent-session-types";
import { isLegacyImageDescription } from "./session/queued-messages";
import {
	createAuthStorageSettingsSync,
	discoverSessionAuthStorage as discoverAuthStorage,
} from "./session/auth-broker-config";
import type { AuthStorage } from "./session/auth-storage";
import { CostCapError, type CostGateApi, guardStreamFn } from "./session/cost-gate";
import {
	CREDENTIAL_DISABLED_NOTICE_SOURCE,
	formatCredentialDisabledNotice,
} from "./session/credential-disabled-notice";
import {
	createSessionDateCwdReminderJournal,
	type DateCwdReminderJournal,
	DateCwdReminderInjector,
} from "./session/date-cwd-reminder";
import { createInterruptedToolResults, createInterruptedTurnAbortMessage } from "./session/exit-diagnostics";
import { recoverInlineSloppyEdit } from "./session/inline-edit-recovery";
import {
	type CustomMessage,
	convertToLlm,
	LSP_LATE_DIAGNOSTIC_MESSAGE_TYPE,
	replaceLlmImagesWithText,
	USER_INTERRUPT_LABEL,
	wrapSteeringForModel,
} from "./session/messages";
import {
	clampProviderContextImageBytes,
	clampProviderContextImages,
	dropUnreadableContextImages,
} from "./session/provider-image-budget";
import {
	expandDefaultRetryFallbackChains,
	findRetryFallbackCandidates,
	installRetryFallbackRole,
	type RetryFallbackResolutionContext,
	resolveRetryFallbackChainKey,
} from "./session/retry-fallback-chains";
import { describeUsageFallback } from "./session/retry-fallback-reason";
import { kUsageLimitRequestProvider } from "./session/turn-recovery";
import { getReadableCompactionEntry, getRestorableSessionModels } from "./session/session-context";
import { completionRecord, journalCompletion } from "./session/model-usage-journal";
import { SessionManager } from "./session/session-manager";
import { cfgOffline } from "./config/auxiliary-model-policy";
import {
	collectMountedMCPToolRoutes,
	projectMountedMCPToolCommandGuidance,
	type SettingsGatedToolDelta,
	type SystemPromptRebuilder,
	standbyTools,
} from "./session/session-tools";
import { anthropicSlowModeHasNoSiblingHeadroom } from "./session/anthropic-slow-mode";
import {
	CacheWarmer,
	type CacheWarmingMode,
	capCacheWarmingMode,
	resolveBridgeCompactionThreshold,
} from "./session/cache-warmer";
import { SessionModelRestoreError } from "./session/model-restore-error";
import { resolvePrewalkTarget } from "./session/prewalk-target";
import { createSettingsAwareStreamFn } from "./session/settings-stream-fn";
import { SettingsToolCallLoopGuard } from "./session/settings-tool-call-loop-guard";
import {
	type BuildSystemPromptResult,
	buildSystemPrompt as buildSystemPromptInternal,
	cfgSystemPromptInputs,
	composeAppendPrompt,
	type EvalPreludeDefinition,
	loadProjectContextFiles as loadContextFilesInternal,
	projectSystemPromptToolMetadata,
	withoutAgentsMd,
} from "./system-prompt";
import type { AgentDefinition, HostedSubagents } from "./task/types";
import { refreshAgentDiscovery } from "./task";
import { modelGrantAdvertisementNeedsCatalog } from "./task/model-approval";
import { AgentOutputManager } from "./task/output-manager";
import { wrapStreamFnWithProviderConcurrency } from "./task/provider-concurrency";
import { sessionDelegationBias } from "./task/prompt-policy";
import { spawnRootSessionId } from "./task/root-session";
import { isScoutSpawnable } from "./task/spawn-policy";
import type { StructuredSubagentSchemaMode } from "./task/task-details";
import {
	AUTO_THINKING,
	concreteThinkingLevel,
	newSessionThinkingLevel,
	parseConfiguredThinkingLevel,
	parseThinkingLevel,
	resolveConfiguredThinkingLevel,
	shouldDisableReasoning,
	type ThinkingLevelCeiling,
	toReasoningEffort,
} from "./thinking/levels";
import { type ConfiguredThinkingLevel } from "./utils/render-utils";
import { EditTool } from "./edit";
import { getEditStore } from "./edit/store";
import { TaskTool } from "./task";
import { WebSearchTool } from "./web/search";
import { BashTool } from "./tools/bash";
import { defaultLoadModeForToolName } from "./tools/essential-tools";
import { GlobTool } from "./tools/glob";
import { GrepTool } from "./tools/grep";
import { ReadTool } from "./tools/read";
import {
	BUILTIN_TOOLS,
	createTools,
	createToolCommandState,
	type DeferredDiagnosticsEntry,
	HIDDEN_TOOLS,
	isBuiltinTaskPlanned,
	resolveBuiltinToolPlan,
	SETTINGS_GATED_BUILTIN_TOOL_NAMES,
	type Tool,
	type ToolSession,
} from "./tools/registry";
import { SPECIAL_TOOL_NAMES, specialToolApplies } from "./tools/special-tools";
import {
	isMountableAsToolCommand,
	listToolCommands,
	planToolCommandPromptDocs,
	renderToolCommandPromptDocs,
	resolveMountedToolCommandExecutable,
	toolCommandEntries,
	toolCommandHostAvailable,
} from "./tools/tool-commands";
import { ToolConversationState } from "./tools/tool-state";
import { WriteTool } from "./tools/write";
import { isMCPToolName, normalizeToolNames, presentationOrder } from "./tools/builtin-names";
import { ToolContextStore, type ToolSecretBoundary } from "./tools/context";
import { isIrcEnabled } from "./irc/messaging";
import { wrapToolWithMetaNotice } from "./tools/output-meta";
import { isFilesystemSourcePath } from "./tools/path-utils";
import { resolveActiveRepoContext } from "./utils/active-repo-context";
import { EventBus } from "./utils/event-bus";
import { normalizeProviderContextImagesForModel } from "./utils/image-loading";
import { ImageDescriptions, shouldDescribeImagesForTextModel } from "./utils/image-vision-fallback";
import { formatLocalCalendarDate } from "./utils/local-date";
import { normalizePromptPath } from "./utils/prompt-path";
import { buildNamedToolChoice } from "./utils/tool-choice";
import { registerLocalInferenceApi } from "./tiny/local-inference-api";
import { shutdownTinyTitleClient } from "./tiny/title-client";
import { buildWorkspaceTree, type WorkspaceTree } from "./workspace-tree";

import {
	cfgAsyncMaxJobs,
	cfgSecurityEnabled,
	cfgToolsAbortOnFabricatedResult,
	cfgToolsIntentTracing,
	cfgToolsMaxTimeout,
	cfgToolsCommands,
	cfgToolsCommandDocs,
	cfgToolsCommandInline,
	cfgSessionToolGates,
} from "./tools/settings";
import { cfgToolsFormat } from "./session/context-settings";
import {
	cfgDefaultThinkingLevel,
	cfgEncourageEdits,
	cfgExternalThinking,
	cfgFollowUpMode,
	cfgGitChildRepoDiscovery,
	cfgImagesBlockImages,
	cfgImagesNoAutoResize,
	cfgIncludeModelInPrompt,
	cfgIncludeWorkspaceTree,
	cfgInlineToolDescriptors,
	cfgInterruptMode,
	cfgPersonality,
	cfgProviderAppendOnlyContext,
	cfgProvidersCacheWarming,
	cfgProvidersCacheWarmingCompactPercent,
	cfgProvidersCacheWarmingCompactTokens,
	cfgProvidersCacheWarmingStrategy,
	cfgProvidersKimiApiFormat,
	cfgRetryFallbackChains,
	cfgRetryModelFallback,
	cfgRetryUsageAwareFallback,
	cfgRetryUsageReservePct,
	cfgRetryUsageReservePolicy,
	cfgSampling,
	cfgSkillful,
	cfgStartupQuiet,
	cfgSteeringMode,
	cfgThinkingBudgets,
	cfgTiers,
	systemPromptTemplatePatterns,
} from "./session/settings";
import {
	cfgCommandsEnableClaudeProject,
	cfgCommandsEnableOpencodeProject,
	cfgDisabledExtensions,
	cfgExtensions,
	cfgSkills,
	type SkillsSettings,
} from "./extensibility/settings";
import { cfgDisabledProviders, cfgEnabledModels, cfgModelRoles } from "./config/model-settings";
import { cfgEditRecoverInlineEdits } from "./edit/settings";
import {
	cfgMcpAllowedServers,
	cfgMcpEnableProjectConfig,
	cfgMcpNotificationDebounceMs,
	cfgMcpNotifications,
	cfgMcpIdleStopMinutes,
	cfgMcpShared,
	cfgMcpStartupTimeoutMs,
} from "./mcp/settings";
import { maskAssistantMessage, obfuscateProviderError, obfuscateProviderStream } from "./secrets/provider-stream";
import { SessionSecrets } from "./secrets/session-secrets";
import { cfgSecretsEnabled, isSecretsPasteEnabled, isSecretsScannerEnabled } from "./secrets/settings";
import { SecretWireNumbers, SecretWireRequest } from "./secrets/wire-aliases";
import { cfgWorkspaceAdditionalDirectories } from "./session/context-settings";
import { cfgTaskBatch, cfgTaskCrossInstance, cfgTaskDisabledAgents, cfgTaskEager, ovnfsCommand } from "./task/settings";

const NON_DEOBFUSCATED_TOOLS = new Set(["task", "ask", "report_issue"]);

/** Agent-level tool-call switches, snapshotted by the agent loop per prompt run. */
const cfgToolCallSwitches = combine({
	intentTracing: cfgToolsIntentTracing,
	abortOnFabricatedResult: cfgToolsAbortOnFabricatedResult,
});

/**
 * Whether tool calls carry {@link INTENT_FIELD}: an explicit `tools.intentTracing` (any settings layer
 * or `PI_INTENT_TRACING`) wins; unset, it follows {@link isInteractiveHost} — on in the interactive TUI
 * and its subagents, whose transcript and task progress show intents, off in print, RPC, ACP, and SDK
 * processes, where the field only costs tokens.
 */
function intentTracingActive(settings: Settings): boolean {
	return cfgToolsIntentTracing.isConfigured(settings) ? cfgToolsIntentTracing.get(settings) : isInteractiveHost();
}

/** Settings skill and file slash-command discovery reads (provider sources gated by `disabledProviders`). */
const cfgSkillsAndCommandsDiscovery = combine({
	skills: cfgSkills,
	commandsClaudeProject: cfgCommandsEnableClaudeProject,
	commandsOpencodeProject: cfgCommandsEnableOpencodeProject,
	disabledProviders: cfgDisabledProviders,
});

/** Settings deciding which configured extension sources a session loads. */
const cfgExtensionSources = combine({ extensions: cfgExtensions, disabledExtensions: cfgDisabledExtensions });

type McpNotificationEntry = {
	serverName: string;
	uri: string;
};

function buildMcpNotificationBatchMessage(entries: McpNotificationEntry[]): AgentMessage | null {
	const resources: McpNotificationEntry[] = [];
	const seen = new Set<string>();
	for (const entry of entries) {
		const key = `${entry.serverName}\0${entry.uri}`;
		if (seen.has(key)) continue;
		seen.add(key);
		resources.push(entry);
	}
	if (resources.length === 0) return null;
	const lines = [`[MCP notification] ${resources.length} resource(s) updated:`];
	for (const resource of resources) {
		lines.push(`- server="${resource.serverName}" uri=${resource.uri}`);
	}
	lines.push('Use read(path="mcp://<uri>") to inspect if relevant.');
	return {
		role: "user",
		content: [{ type: "text", text: lines.join("\n") }],
		attribution: "agent",
		timestamp: Date.now(),
	};
}

function createPendingMCPTool(name: string): Tool {
	const parsed = parseMCPToolName(name);
	const serverName = parsed?.serverName;
	const mcpToolName = parsed?.toolName ?? name;
	const label = serverName ? `${serverName}/${mcpToolName}` : name;
	const message = serverName
		? `MCP server "${serverName}" is still connecting; tool "${name}" is not yet available. Retry after the MCP connection completes.`
		: `MCP discovery is still in progress; tool "${name}" is not yet available. Retry after MCP connection completes.`;
	const tool: Tool & { mcpServerName?: string; mcpToolName?: string } = {
		name,
		label,
		description: `Pending MCP tool. ${message}`,
		parameters: {
			type: "object",
			properties: {},
			additionalProperties: true,
		},
		approval: "write",
		intent: "omit",
		mcpServerName: serverName,
		mcpToolName,
		async execute() {
			return {
				content: [{ type: "text", text: message }],
				details: { serverName, mcpToolName, isError: true },
				isError: true,
			};
		},
	};
	return tool;
}

function collectPendingMCPToolNames(explicitToolNames: readonly string[] | undefined): string[] {
	const names = new Set<string>();
	for (const name of explicitToolNames ?? []) {
		const normalized = name.toLowerCase();
		if (isMCPToolName(normalized)) names.add(normalized);
	}
	return [...names];
}

function logMCPLoadErrors(errors: MCPLoadResult["errors"]): void {
	for (const [serverName, error] of errors) {
		logger.error("MCP tool load failed", { path: `mcp:${serverName}`, error });
	}
}

function applyMCPEnvironment(result: { exaApiKeys: string[] }): void {
	if (result.exaApiKeys.length > 0 && !$env.EXA_API_KEY) {
		Bun.env.EXA_API_KEY = result.exaApiKeys[0];
	}
}

// Types
export interface CreateAgentSessionOptions {
	/** Working directory for project-local discovery. Default: getProjectDir() */
	cwd?: string;
	/** Additional workspace directories beyond cwd (multi-root), absolute or cwd-relative. */
	additionalDirectories?: string[];
	/** Global config directory. Default: ~/.omp/agent */
	agentDir?: string;
	/** Spawns to allow. Default: "*" */
	spawns?: string;
	/** Subagents run as this session narrowed, on the host's prompt, tools and limits (see {@link HostedSubagents}). */
	hostedSubagents?: HostedSubagents;
	/**
	 * Applied to every final tool result last, after secret obfuscation: an executed tool's, after the extensions'
	 * `tool_result` handlers, and the ones the loop makes itself (arguments its schema refused, an unknown tool, an
	 * abort), which no extension's `tool_result` sees. Not to a streamed update of a running call.
	 */
	boundToolResult?: (result: AgentToolResult<unknown>) => AgentToolResult<unknown>;
	/** User-authorized model agents inherited from the parent session for nested delegation. */
	inheritedSessionAgents?: readonly AgentDefinition[];
	/** User-authorized secrets inherited by a child, never loaded from unrelated sessions. */
	inheritedNamedSecrets?: readonly NamedSecretEntry[];
	/** Child key scope for reconstructing the same keyed tokens as the parent. */
	inheritedSecretKeyDir?: string;

	/** Auth storage for credentials. Default: discoverAuthStorage(agentDir) */
	authStorage?: AuthStorage;
	/** Model registry. Default: constructed from <agentDir>/models.yml */
	modelRegistry?: ModelRegistry;
	/**
	 * Request credential resolver. Defaults to the model registry's normal
	 * session-affine resolver. Security scans use this narrow seam to keep one
	 * durable OAuth row pinned for the operation without changing ordinary
	 * provider routing.
	 */
	getApiKey?: AgentOptions["getApiKey"];
	/**
	 * Session whose stored credential affinities are copied into this session
	 * before any child credential operation: explicit pins always, automatic
	 * affinity only for providers this session's own transcript has not pinned.
	 * @internal
	 */
	credentialSourceSessionId?: string;
	/**
	 * OAuth account pools for this session: provider id → identity keys (see
	 * `AuthStorage.sessions.restrict`). A listed provider authenticates only with
	 * those accounts, never another account or an API key, and requests fail
	 * when none of them can serve. Applied after {@link credentialSourceSessionId}
	 * affinity is copied, and enforced on every key lookup through the session's
	 * model registry, whatever provider session id it carries (title generation,
	 * advisors, subagents this session spawns). A custom {@link getApiKey}
	 * bypasses it.
	 */
	oauthAccountPools?: OAuthAccountPools;

	/** Model to use. Default: from settings, else first available */
	model?: Model;
	/** Role whose alias selected {@link model} (CLI `--model pi/<role>`); retries walk that role's fallback chain. */
	modelRole?: string;
	/**
	 * Allow an explicit {@link model} to be rebound to its same-selector registry
	 * entry after initial background discovery. The CLI enables this for models
	 * it resolved from the registry; SDK-supplied model objects default to false
	 * so caller-owned routing and limits remain authoritative.
	 */
	rebindModelAfterDiscovery?: boolean;
	/**
	 * Skip retry.fallbackChains validation while building the session; the host
	 * MUST call `session.validateRetryFallbackChains()` once its first frame is
	 * up. Validation composes the catalog slice of every provider a chain names,
	 * so interactive startup keeps it off the first-frame path.
	 */
	deferRetryFallbackValidation?: boolean;
	/** @internal Reuse catalog reads made while preparing this launch. */
	hydrateStartupModelCaches?: HydrateStartupModelCaches;
	/** @internal Interactive host starts any deferred offline catalog reads after its first live frame. */
	deferStartupModelCacheHydration?: boolean;
	/** @internal Leave speculative credential reads and MCP discovery to the interactive host's warmup. */
	deferInteractiveStartupWork?: boolean;
	/** Raw model pattern(s) (e.g. from --model CLI flag) to resolve after extensions load.
	 * Used when model lookup is deferred because extension-provided models aren't registered yet. */
	modelPattern?: string | string[];
	/**
	 * Parent model selector a subagent falls back to when its deferred patterns
	 * resolve to no model, or to one without credentials.
	 */
	modelPatternParentFallback?: string;
	/** Role name used to install retry fallbacks after deferred subagent patterns resolve. */
	modelPatternFallbackRole?: string;
	/** Validated inherited retry chain for a deferred singleton pattern; empty explicitly disables fallbacks. */
	modelPatternDefaultFallbackChain?: string[];
	/**
	 * Called with the model of every main-loop request before it is sent; throw to
	 * refuse it. Per-call `model` subagents use it so no switch reaches a model the
	 * operator did not approve.
	 */
	assertDispatchModel?: (model: Model) => void;
	/**
	 * Disable retry fallback, context promotion and usage-aware fallback: the turn retries on, or fails
	 * with, its own model instead. Startup model selection, and the return to the primary after a
	 * startup fallback, are not affected. Per-call `model` subagents set it.
	 */
	disableModelFallback?: boolean;
	/** Never opt requests into a provider's optional server-side model fallback. Per-call `model` subagents set it. */
	disableServerSideFallback?: boolean;
	/** Thinking selector. Default: from settings, else unset */
	thinkingLevel?: ConfiguredThinkingLevel;
	/** Hard ceiling on the session's thinking effort (e.g. a task spawn's `task.maxEffort`-capped hint); retry-fallback recovery re-clamps to it. */
	thinkingLevelCeiling?: ThinkingLevelCeiling;
	/** OpenAI service-tier override for this session. `null` omits `service_tier`. */
	openAIServiceTier?: ServiceTier | null;
	/**
	 * Speed from a `--model …:<speed>` suffix: sets the startup model's family tier (`std` clears it)
	 * over the configured, resumed, and `openAIServiceTier` tiers. Ignored when the model cannot run it.
	 */
	modelSpeed?: ModelSpeed;
	/**
	 * Highest prompt-cache warming mode for this session's main loop; the
	 * effective mode is the lower of this and `providers.cacheWarming`.
	 * Defaults to `"idle"` (the setting alone decides). Task subagents pass
	 * `"streaming"` so their long tool waits are bridged but nothing warms
	 * after they settle; one-shot sessions (standalone compaction, agentic
	 * commit, worker warm-up) pass `"off"`, which builds no warmer.
	 */
	cacheWarming?: CacheWarmingMode;
	/**
	 * Per-family service tiers for this session, replacing the `tier.*` settings
	 * and any persisted tier history. Called once the initial model is final —
	 * after deferred `modelPattern` resolution and auth fallback — so the caller
	 * can scope a tier to that model's provider family. The result is always
	 * persisted, even when empty, so resume and cold revival restore it instead
	 * of re-deriving tiers from settings.
	 */
	resolveServiceTierByFamily?: (model: Model | undefined) => ServiceTierByFamily;
	/** Models available for cycling (Ctrl+P in interactive mode) */
	scopedModels?: Array<{ model: Model; thinkingLevel?: ThinkingLevel }>;
	/** The cycling scope was derived from enabledModels rather than an explicit override. */
	scopedModelsFromSettings?: boolean;
	/** Prewalk from the starting model to a fast/cheap target at the first edit/write once the todo list exists. */
	prewalk?: Prewalk;
	/** CLI prewalk selector awaiting extension provider registration; patterns retain role fallback order. */
	deferredPrewalk?: { target: string; patterns: string[] };
	/** Host-owned display sink for non-fatal startup prewalk warnings. */
	onPrewalkWarning?: (warning: string) => void;
	/** Keep `prewalk.auto` away from the startup session (`--no-prewalk`); `/new` lifts it. */
	suppressAutoPrewalk?: boolean;
	/**
	 * Session is IRC-routable before its owner sends the first prompt (task executor spawns): until
	 * then, incoming IRC messages queue for that prompt's turn instead of waking one without it.
	 */
	awaitingAssignment?: boolean;
	/** Force read-only plan mode at start, auto-approve on the model's first resolve call, then switch to execute. */
	planYolo?: PlanYolo;

	/** Send no date/cwd reminder with the first user turn: the host owns every byte the model reads. */
	noDateCwdReminder?: boolean;
	/** Provider-facing system prompt override. Replaces the fully rendered default blocks. */
	systemPrompt?: string | string[] | ((defaultPrompt: string[]) => string | string[]);
	/** Raw template replacing the bundled default system prompt rendering. */
	systemPromptTemplate?: string;
	/** Already-loaded custom prompt text rendered through the bundled custom system prompt template. */
	customSystemPrompt?: string;
	/** Already-loaded text appended through the bundled system prompt templates. */
	appendSystemPrompt?: string;
	/**
	 * Already-loaded title-generation system prompt override (typically
	 * {@link discoverTitleSystemPromptFile} → {@link resolvePromptInput}). When
	 * set, every automatic session-title generation path on this session — the
	 * first-input title and the replan-driven refresh — uses this prompt
	 * instead of the bundled default. Refresh on cwd change via
	 * {@link AgentSession.setTitleSystemPrompt}.
	 */
	titleSystemPrompt?: string;
	/** Optional provider-facing session identifier for prompt caches and sticky auth selection.
	 * Keeps persisted session files isolated while reusing provider-side caches. */
	providerSessionId?: string;
	/** Optional provider-facing prompt cache key, distinct from request lineage. */
	providerPromptCacheKey?: string;
	/** Task-derived cache candidate; applied only when the actual request model opts in. */
	taskPromptCacheKey?: string;
	/** Whether `providerPromptCacheKey` is caller-pinned or inherited from a full fork. */
	providerPromptCacheKeySource?: "explicit" | "fork";
	/** Absolute wall-clock deadline in Unix epoch milliseconds. */
	deadline?: number;
	/** Cost gate of the parent session tree; without one the session starts its own from `session.warnCost` / `session.maxCost`. */
	costGate?: CostGateApi;

	/** Custom tools to register (in addition to built-in tools). Accepts both CustomTool and ToolDefinition. */
	customTools?: (CustomTool | ToolDefinition)[];
	/**
	 * Inline extensions (merged with discovery). In-process child sessions (subagents, `/tan` forks)
	 * rebind these factories; worker-thread subagents cannot import a closure, so they run without
	 * them and the parent logs a warning naming each one. Hooks that must also run there belong in an
	 * extension file ({@link additionalExtensionPaths}).
	 */
	extensions?: ExtensionFactory[];
	/**
	 * Inline extensions bound to this session only: never rebound in child sessions or sent to
	 * worker threads. The interactive CLI installs its Warp event bridge here, which belongs to the
	 * top-level terminal session alone.
	 *
	 * @internal
	 */
	topLevelExtensions?: ExtensionFactory[];
	/** Additional extension paths to load (merged with discovery). */
	additionalExtensionPaths?: string[];
	/** Disable extension discovery (explicit paths still load). */
	disableExtensionDiscovery?: boolean;
	/**
	 * Live extension-root policy inherited by a child session. Keeps recursive
	 * sub-discovery aligned with the parent while `preloadedExtensionPaths` only
	 * optimizes extension-module loading.
	 *
	 * @internal
	 */
	extensionRoots?: () => EffectiveExtensionRoots;
	/**
	 * Pre-loaded extensions (skips file discovery and the per-session factory
	 * call). Used by the CLI when extensions are loaded early to parse custom
	 * flags — the same process owns the returned instances, so reusing them is
	 * safe.
	 *
	 * NEVER pass this across session boundaries (e.g. parent → subagent).
	 * `Extension` instances close over a parent-bound `ExtensionAPI` (cwd,
	 * eventBus, runtime), and reusing them would route tools/handlers/commands
	 * back through the parent. For subagents, forward
	 * {@link preloadedPreparedExtensions} instead.
	 *
	 * @internal
	 */
	preloadedExtensions?: LoadExtensionsResult;
	/**
	 * Extension sources whose binding waits until the session's first
	 * {@link AgentSession.loadDeferredExtensions} call (the CLI starts it once the
	 * composer accepts input; every submission and turn awaits it). They bind
	 * into the session runtime of {@link preloadedExtensions}, after it. Ignored
	 * for restricted-tool sessions.
	 *
	 * @internal
	 */
	deferredExtensionPaths?: readonly string[];
	/**
	 * Pre-discovered extension source paths. When provided, the filesystem-scan
	 * inside `discoverExtensionPaths()` is skipped — the session still calls
	 * `loadExtensions()` itself so each `Extension` is bound to THIS session's
	 * `ExtensionAPI` (cwd, eventBus, runtime).
	 *
	 * Compatibility pass-through for callers that do not have prepared factories.
	 */
	preloadedExtensionPaths?: string[];
	/**
	 * Session-independent imported extension factories. Child sessions, including
	 * restricted children, rebind these to their own ExtensionAPI without
	 * re-evaluating the module graph. Restricted children retain hooks/providers,
	 * but never expose extension-contributed tools.
	 * @internal
	 */
	preloadedPreparedExtensions?: readonly PreparedExtension[];
	/**
	 * Pre-discovered custom-tool source paths from `.omp/tools/`, `.claude/tools/`,
	 * plugins, etc. When provided, the filesystem-scan inside
	 * `discoverCustomToolPaths()` is skipped — subagents inherit the parent's
	 * scan result and call `loadCustomTools()` themselves so each session binds
	 * tools to its OWN `CustomToolAPI` (cwd, exec, pushPendingAction, UI).
	 *
	 * Forwarding the loaded `LoadedCustomTool[]` instances directly would reuse
	 * the parent's session-bound API and route tool execution back through the
	 * parent — wrong for isolated tasks and for pending-action routing.
	 */
	preloadedCustomToolPaths?: ToolPathWithSource[];

	/** Shared event bus for tool/extension communication. Default: creates new bus. */
	eventBus?: EventBus;

	/**
	 * Root-scoped bus carrying `task:subagent:*` observability frames for this
	 * session and every subagent it spawns. Default: creates a new bus per
	 * root session; `buildSubagentSessionOptions` inherits the spawner's.
	 */
	subagentEventBus?: EventBus;

	/** Skills. Default: discovered from multiple locations */
	skills?: Skill[];
	/** Rules. Default: discovered from multiple locations */
	rules?: Rule[];
	/** Context files (AGENTS.md content). Default: discovered walking up from cwd */
	contextFiles?: Array<{ path: string; content: string }>;
	/** Discover no context files: not from cwd (on start or a cwd change), not for additional workspace roots, and no nested AGENTS.md list. Explicit `contextFiles` still load. Inherited by subagents. */
	noContextFiles?: boolean;
	/** Drop every context file named `AGENTS.md`: from `contextFiles`, cwd discovery, and additional workspace roots. Set for task subagents. */
	excludeAgentsMd?: boolean;
	/** Pre-built workspace tree (skips re-scanning; passed by parents to subagents). */
	workspaceTree?: WorkspaceTree;
	/** Prompt templates. Default: discovered from cwd/.omp/prompts/ + agentDir/prompts/ */
	promptTemplates?: PromptTemplate[];
	/** File-based slash commands. Default: discovered from commands/ directories */
	slashCommands?: FileSlashCommand[];

	/**
	 * Enable MCP capabilities. `false` skips MCP discovery and ignores
	 * `mcpManager`, preventing process-global or inherited MCP access. Default:
	 * true.
	 */
	enableMCP?: boolean;
	/** Existing MCP manager to reuse when MCP is enabled (skips discovery, propagates to toolSession). */
	mcpManager?: MCPManagerApi;
	/**
	 * MCP tools minted from a parent's shared manager (subagent proxies). They
	 * register as manager-owned MCP tools — active from the start and replaced
	 * wholesale by `refreshMCPTools` — so a parent `/mcp reload` can both add
	 * and remove them. Passed as `customTools` they would instead be retained as
	 * extension-owned tools across every refresh. A same-named `customTools`
	 * entry keeps precedence and drops the proxy. Ignored for restricted sessions.
	 */
	mcpTools?: CustomTool[];
	/** This session's view of {@link mcpManager} when it shares one it does not own (subagents); see `MCPManagerApi.getTools`. */
	mcpToolScope?: MCPToolScope;
	/** Refreshes this session's MCP tools from {@link mcpManager}'s current view at once; set by the follower of a shared manager (`ToolSession.syncMCPTools`). */
	syncMCPTools?: () => Promise<void>;

	/** Enable LSP integration (tool, formatting, diagnostics, warmup). Default: true */
	enableLsp?: boolean;
	/** Restrict LSP to navigation and diagnostics even when enabled. Defaults to true for restricted sessions. */
	lspReadOnly?: boolean;
	/** Whether this invocation may expose IRC. `false` removes it even for subagents. */
	enableIrc?: boolean;
	/** Skip subprocess-kernel availability checks and prelude warmup */
	skipPythonPreflight?: boolean;
	/** Tool names explicitly requested (enables disabled-by-default tools) */
	toolNames?: string[];
	/** Names from `toolNames` that a fork inherits as tool commands rather than explicit top-level tools. */
	mountedToolNames?: string[];
	/** Limit the session to explicitly supplied tool names, without discovered extras. */
	restrictToolNames?: boolean;
	/**
	 * Permit only caller-supplied SDK custom tools inside a restricted session.
	 * They must still be named in {@link toolNames}; discovered extensions, MCP,
	 * and ambient custom tools remain disabled. Default: false.
	 */
	allowRestrictedCustomTools?: boolean;
	/**
	 * Admit tools registered by this restricted session's bound extensions
	 * ({@link preloadedPreparedExtensions}), including same-name overrides of
	 * built-ins. Extension sources stay restricted (no discovery, inline
	 * `extensions`, or extension paths). An admitted tool starts active only
	 * when named in {@link toolNames}; the extension may enable it later via
	 * `pi.setActiveTools`. Restricted subagents spawned from this session
	 * (task tool, revival) inherit the opt-in. Default: false.
	 */
	allowRestrictedExtensionTools?: boolean;

	/** Output schema for structured completion (subagents). */
	outputSchema?: unknown;
	/** Enforcement policy for {@link outputSchema}; defaults to legacy permissive behavior. */
	outputSchemaMode?: StructuredSubagentSchemaMode;
	/** Whether to include the yield tool by default */
	requireYieldTool?: boolean;
	/**
	 * Whether this top-level session takes over, until disposed, the process-global state that
	 * follows one settings instance: setting effects and capability provider toggles. Helper
	 * sessions a host session spawns on its behalf (security scan, agent-spec generation) pass
	 * `false`. Subagents (`parentTaskPrefix`/`taskDepth`) never bind. Default: true.
	 */
	bindProcessState?: boolean;
	/** Task recursion depth (for subagent sessions). Default: 0 */
	taskDepth?: number;
	/**
	 * Mark the session as a `/tan` fork: an idle wait then steers the fork to
	 * wait again while its assignment is blocked.
	 */
	tanFork?: boolean;
	agentId?: string;
	agentDisplayName?: string;
	agentName?: string;
	agentRegistry?: AgentRegistryApi;
	expectedAgentRef?: AgentRef | null;
	parentTaskPrefix?: string;
	asyncJobManager?: AsyncJobManagerApi;
	jobWidgetAuthor?: unknown;
	jobCaptionWriter?: unknown;
	parentAgentId?: string;
	/** Identity of the live spawning session, recorded alongside its registry id. */
	parentSessionKey?: string;
	/**
	 * Id of the main session whose subagent tree this session joins, which its own spawns join too
	 * (`ToolSession.getRootSessionId`). Undefined for a main session, and for a subagent spawned under none.
	 */
	rootSessionId?: string;

	/** Session manager. Default: session stored under the configured agentDir sessions root */
	sessionManager?: SessionManager;

	/** Override local:// protocol options for subagent local:// sharing. Default: uses the session's own artifacts dir and session ID. */
	localProtocolOptions?: LocalProtocolOptions;

	/** Settings instance. Default: Settings.init({ cwd, agentDir }) */
	settings?: Settings;
	/**
	 * Legacy alias for `settings`. Older Pi extensions pass SettingsManager.create(...)
	 * through this field; accept it so their SDK calls keep the configured settings.
	 */
	settingsManager?: Settings | Promise<Settings>;

	/** Whether UI is available (enables interactive tools like ask). Default: false */
	hasUI?: boolean;
	/**
	 * When a resumed session's saved models cannot be restored even after
	 * discovery, allow continuing with a warning on another model: the settings
	 * default at startup (`modelFallbackMessage`), or the current model when
	 * `switchSession` later opens another session. Applies only when `hasUI` is
	 * true and `retry.modelFallback` is on; otherwise `createAgentSession` and
	 * `switchSession` throw `Could not restore model <provider/id>`. Hosts whose
	 * `hasUI` only enables tool dialogs and cannot show the warning (rpc-ui) set
	 * this to false. Default: true.
	 */
	allowSessionModelFallback?: boolean;
	/**
	 * A human can answer synchronous prompts even without a terminal UI (e.g. an
	 * ACP client rendering elicitation forms). Enables `ask` without enabling
	 * TUI-only session behavior such as eager LSP warmup. An explicit `false` also
	 * keeps saved-reset consent off the extension UI context. Default: `hasUI`.
	 */
	interactivePrompts?: boolean;
	/** Keep `ask` advertised in a headless fork sharing a parent's tool-schema prefix; calls still fail without UI. */
	advertiseHeadlessAsk?: boolean;
	/**
	 * Register the `vibe_*` tools in a fork of a vibe-mode parent (a `/tan` clone) so it keeps the
	 * parent's tool-schema prefix; every call fails. Ignored for top-level sessions, which own the real
	 * vibe tools.
	 */
	advertiseVibeTools?: boolean;
	/**
	 * Whether `read` treats an edit tool as available (hashline output and description), overriding the
	 * value derived from {@link toolNames}. A `/tan` clone passes its parent's value: a vibe-mode parent
	 * keeps `edit` registered but inactive, and its `read` schema must match for the clone to share the
	 * parent's prompt cache.
	 */
	hasEditTool?: boolean;
	/**
	 * The user approves agent `cfg://` settings writes through the process-global
	 * host (`setCfgApprovalHost`). Only the top-level TUI session sets this; every
	 * other session gets no `cfg://` in its prompt and has writes refused. Default: false.
	 */
	settingsApproval?: boolean;
	/**
	 * Replies render in omp's own TUI transcript, which draws Mermaid, ```svg
	 * figures and table charts; only then does the system prompt mention them.
	 * Print, RPC, ACP and subagent sessions read replies as text. Default: false.
	 */
	tuiTranscript?: boolean;
	/**
	 * Name the unnamed session from the operator's messages once each reply begins
	 * (see `title.generator`). Only the interactive TUI sets this; ignored for subagents. Default: false.
	 */
	autoTitle?: boolean;
	/**
	 * Read each file or folder a prompt names after `@` and add it to the request. A host that judges every
	 * read before it runs turns this off: a mention is read with no tool call. Default: true.
	 */
	fileMentions?: boolean;
	/**
	 * Hold background routing-hint compression (MCP namespace hints) until
	 * {@link AgentSession.startHintCompression}: resolving its model composes the
	 * whole model catalog. The interactive TUI sets this and starts it after the first frame.
	 * Default: false, which starts it once the session (and so its cost gate) exists.
	 */
	deferHintCompression?: boolean;
	/**
	 * Defer `confirm` reserve-policy fallback until AgentSession prompt-time UI is configured.
	 * ACP uses this while capabilities are negotiated without enabling UI-only tools.
	 */
	deferUsageReserveConfirmation?: boolean;

	/**
	 * Opt-in OpenTelemetry instrumentation forwarded to the underlying Agent.
	 * Passing `{}` enables the loop's GenAI-semantic-convention spans. See
	 * {@link AgentTelemetryConfig} for the full surface (hooks, content capture,
	 * cost estimator, agent identity).
	 *
	 * Safe to enable without an OTEL SDK registered in the host: the
	 * `@opentelemetry/api` package returns a no-op tracer in that case.
	 */
	telemetry?: AgentTelemetryConfig;

	/**
	 * Fired once, when the agent loop hands its first request to the provider
	 * transport (i.e. the `streamFn` wrapper is first invoked). Used to measure
	 * subagent launch latency — the boundary between "session built" and "model
	 * call dispatched". This is the loop's dispatch point, slightly before the
	 * actual provider HTTP call (per-request prep, identical across all
	 * requests, follows it), which is the right granularity for launch timing.
	 */
	onFirstChatDispatch?: () => void;

	/** Whether to auto-approve all tool calls (--auto-approve CLI flag). Default: false */
	autoApprove?: boolean;
}

/** Result from createAgentSession */
export interface CreateAgentSessionResult {
	/** The created session */
	session: AgentSession;
	/** Extensions result (loaded extensions + runtime) */
	extensionsResult: LoadExtensionsResult;
	/** Update tool UI context (interactive mode) */
	setToolUIContext: (uiContext: ExtensionUIContext, hasUI: boolean) => void;
	/** MCP manager for server lifecycle management (undefined if MCP disabled) */
	mcpManager?: MCPManager;
	/** Warning if session was restored with a different model than saved */
	modelFallbackMessage?: string;
	lspServers?: unknown[];
	startBackgroundModelDiscovery?: () => Promise<void>;
	/** @internal Replay the remaining offline catalog before starting interactive background discovery. */
	hydrateDeferredModelCaches?: () => Promise<void>;
	/** @internal Starts deferred MCP discovery and credential prefetch once the composer is live. */
	startDeferredInteractiveWork?: () => void;
	/** Shared event bus for tool/extension communication */
	eventBus: EventBus;
	/** Root-scoped bus carrying this session tree's `task:subagent:*` frames. */
	subagentEventBus?: EventBus;
}

export type DialectFormat = "auto" | "native" | Dialect;

export function resolveDialect(
	format: DialectFormat,
	model: (Pick<Model, "supportsTools"> & Partial<Pick<Model, "id">>) | undefined,
): Dialect | undefined {
	if (format === "native") return undefined;
	if (format === "auto") {
		if (model?.supportsTools !== false) return undefined;
		if (!model.id) return "glm";
		const preferred = preferredDialect(model.id);
		return preferred === FALLBACK_DIALECT ? "glm" : preferred;
	}
	return format;
}

// Re-exports

export type { PromptTemplate } from "./config/prompt-templates";
export { Settings } from "./config/settings";
export type { SkillsSettings } from "./extensibility/settings";
export type { CustomTool, CustomToolFactory } from "./extensibility/custom-tools/types";
export type * from "./extensibility/extensions";
export type { Skill } from "./extensibility/skills";
export type { FileSlashCommand } from "./extensibility/slash-commands";
export type { MCPManager, MCPServerConfig, MCPServerConnection, MCPToolsLoadResult } from "./mcp";
// Agent registry: pass a private instance per `createAgentSession` when
// embedding several concurrent top-level sessions in one process (the default
// global registry admits only one "Main" per process generation).
export { type AgentRef, AgentRegistry, MAIN_AGENT_ID } from "./registry/agent-registry";
export type { Tool } from "./tools";
export { buildDirectoryTree, buildWorkspaceTree, type DirectoryTree, type WorkspaceTree } from "./workspace-tree";

export {
	// Individual tool classes (for custom usage)
	BashTool,
	// Tool classes and factories
	BUILTIN_TOOLS,
	createTools,
	EditTool,
	GlobTool,
	GrepTool,
	HIDDEN_TOOLS,
	ReadTool,
	type ToolSession,
	WebSearchTool,
	WriteTool,
};

// Helper Functions

// Discovery Functions

export { discoverAuthStorage };
export { discoverSessionExtensionPaths, loadSessionExtensions };
export { SessionModelRestoreError, resolvePrewalkTarget };

/**
 * Discover extensions from cwd.
 */
export async function discoverExtensions(cwd?: string): Promise<LoadExtensionsResult> {
	const resolvedCwd = cwd ?? getProjectDir();

	return discoverAndLoadExtensions([], resolvedCwd);
}

type CliExtensionProviderOptions = ExtensionDiscoveryOptions & {
	/** Discover extension model catalogs after registration (default true); usage-only commands skip it. */
	discoverModels?: boolean;
};

/**
 * Load discovered/configured extensions and register their providers into
 * `modelRegistry`, then discover the dynamic provider catalogs. One-shot CLIs
 * (`omp bench`, dry-balance) build a bare {@link ModelRegistry} that only knows
 * built-in catalog providers; without this, providers contributed by an
 * extension (e.g. a custom OpenAI-compatible provider under
 * `~/.omp/agent/extensions/`) never reach model resolution. Mirrors the
 * session / `omp models` path: drain the queued provider registrations, then
 * `refreshRuntimeProviders` so dynamically-discovered models exist before
 * selectors are resolved, unless `discoverModels: false` (e.g. `omp usage`,
 * which needs only registered usage providers).
 */
export async function loadCliExtensionProviders(
	modelRegistry: ModelRegistry,
	settings: Settings,
	cwd: string,
	options: CliExtensionProviderOptions = {},
): Promise<void> {
	const eventBus = new EventBus();
	const extensionsResult = await loadSessionExtensions(options, cwd, settings, eventBus);
	const activeSources = extensionsResult.extensions.map(extension => extension.path);
	modelRegistry.syncExtensionSources(activeSources);
	modelRegistry.clearSourceRegistrations(new Set(activeSources));
	for (const { name, config, sourceId } of extensionsResult.runtime.pendingProviderRegistrations) {
		modelRegistry.registerProvider(name, config, sourceId);
	}
	extensionsResult.runtime.pendingProviderRegistrations = [];
	if (options.discoverModels !== false) await modelRegistry.refreshRuntimeProviders();
}

/**
 * Discover skills from cwd and agentDir.
 */
export async function discoverSkills(
	cwd?: string,
	_agentDir?: string,
	settings?: SkillsSettings & Pick<LoadSkillsOptions, "disabledExtensions">,
): Promise<{ skills: Skill[]; warnings: SkillWarning[] }> {
	return await loadSkillsInternal({
		...settings,
		cwd: cwd ?? getProjectDir(),
	});
}

/**
 * Discover context files (AGENTS.md) walking up from cwd.
 * Returns files sorted by depth (farther from cwd first, so closer files appear last/more prominent).
 */
export async function discoverContextFiles(
	cwd?: string,
	_agentDir?: string,
	disabledExtensions?: string[],
): Promise<Array<{ path: string; content: string; depth?: number }>> {
	return await loadContextFilesInternal({
		cwd: cwd ?? getProjectDir(),
		disabledExtensions,
	});
}

/**
 * Discover prompt templates from cwd and agentDir.
 */
export async function discoverPromptTemplates(cwd?: string, agentDir?: string): Promise<PromptTemplate[]> {
	return await loadPromptTemplatesInternal({
		cwd: cwd ?? getProjectDir(),
		agentDir: agentDir ?? getAgentDir(),
	});
}

/**
 * Discover file-based slash commands from commands/ directories.
 */
export async function discoverSlashCommands(cwd?: string): Promise<FileSlashCommand[]> {
	return loadSlashCommandsInternal({ cwd: cwd ?? getProjectDir() });
}

/**
 * Discover MCP servers from .mcp.json files.
 * Returns the manager and loaded tools.
 */
export async function discoverMCPServers(cwd?: string): Promise<MCPToolsLoadResult> {
	const resolvedCwd = cwd ?? getProjectDir();
	return discoverAndLoadMCPTools(resolvedCwd);
}

// API Key Helpers

// System Prompt

export interface BuildSystemPromptOptions {
	tools?: Tool[];
	skills?: Skill[];
	contextFiles?: Array<{ path: string; content: string }>;
	cwd?: string;
	customPrompt?: string;
	/** Raw template replacing the bundled default system prompt rendering. */
	systemPromptTemplate?: string;
	appendPrompt?: string;
	inlineToolDescriptors?: boolean;
	includeWorkspaceTree?: boolean;
	/** Include the read-only security:// resource inventory entry. Default: false. */
	securityEnabled?: boolean;
	/** Eval preludes to advertise; each contributes its `guidance` block. Default: none. */
	evalPreludes?: readonly Pick<EvalPreludeDefinition, "name" | "guidance">[];
}

/**
 * Build the default provider-facing system prompt blocks.
 *
 * The returned `systemPrompt` preserves the stable harness prompt and dynamic project context
 * as separate entries so providers can cache prompt prefixes without concatenating blocks.
 */
export async function buildSystemPrompt(options: BuildSystemPromptOptions = {}): Promise<BuildSystemPromptResult> {
	const toolNames = options.tools?.map(tool => tool.name);
	const toolMap = options.tools ? new Map(options.tools.map(tool => [tool.name, tool])) : undefined;
	const promptTools = toolMap
		? projectSystemPromptToolMetadata(
				toolMap,
				options.inlineToolDescriptors ? { mode: "full" } : { mode: "compact", toolNames: toolNames ?? [] },
			)
		: undefined;
	return await buildSystemPromptInternal({
		cwd: options.cwd,
		customPrompt: options.customPrompt,
		systemPromptTemplate: options.systemPromptTemplate,
		skills: options.skills,
		contextFiles: options.contextFiles,
		appendSystemPrompt: options.appendPrompt,
		inlineToolDescriptors: options.inlineToolDescriptors,
		includeWorkspaceTree: options.includeWorkspaceTree,
		securityEnabled: options.securityEnabled,
		evalPreludes: options.evalPreludes,
		toolNames,
		tools: promptTools,
	});
}

// Internal Helpers

function createCustomToolContext(ctx: ExtensionContext): CustomToolContext {
	return {
		sessionManager: ctx.sessionManager,
		modelRegistry: ctx.modelRegistry,
		model: ctx.model,
		isIdle: ctx.isIdle,
		hasQueuedMessages: ctx.hasPendingMessages,
		abort: ctx.abort,
		localProtocolOptions: ctx.localProtocolOptions,
		// The call's own UI, not the extension's: plain RPC mode gives tools none.
		ui: ctx.toolContext?.ui,
		hasUI: ctx.toolContext?.hasUI,
		toolCall: ctx.toolContext?.toolCall,
	};
}

function isCustomTool(tool: CustomTool | ToolDefinition): tool is CustomTool {
	// To distinguish, we mark converted tools with a hidden symbol property.
	// If the tool doesn't have this marker, it's a CustomTool that needs conversion.
	return !("__isToolDefinition" in tool);
}

function isLegacyBuiltinToolDefinition(tool: CustomTool | ToolDefinition): boolean {
	return !isCustomTool(tool) && "__ompLegacyBuiltinTool" in tool && tool.__ompLegacyBuiltinTool === true;
}

const TOOL_DEFINITION_MARKER = Symbol("__isToolDefinition");
/** Matches the truncation applied to per-server instructions inside `rebuildSystemPrompt`. */
const MAX_MCP_INSTRUCTIONS_LENGTH = 4000;
/** Built-ins `createTools` force-includes into explicit tool lists; the active set mirrors them. */
const SESSION_MANAGED_BUILTIN_TOOL_NAMES = ["manage_skill", "learn", "context_notes", "new_context"];

// Helper Functions

export function customToolToDefinition(tool: CustomTool, sourcePath?: string): ToolDefinition {
	const definition: ToolDefinition & { [TOOL_DEFINITION_MARKER]: true } = {
		name: tool.name,
		label: tool.label,
		description: tool.description,
		parameters: tool.parameters,
		hidden: tool.hidden,
		defaultInactive: tool.hidden === true,
		loadMode: defaultLoadModeForToolName(tool.name, tool.loadMode),
		deferrable: tool.deferrable,
		readsSkillUris: tool.readsSkillUris,
		approval: typeof tool.approval === "function" ? tool.approval.bind(tool) : tool.approval,
		// Extension tools take part in Ask-and-remember grants through the same bridge.
		approvalCacheTargets:
			typeof tool.approvalCacheTargets === "function"
				? tool.approvalCacheTargets.bind(tool)
				: tool.approvalCacheTargets,
		// Preserved through RegisteredToolAdapter so MCP-backed tools' explicit
		// `strict: false` (#4336/#4340) survives the custom-tool → definition bridge.
		strict: tool.strict,
		refuseUnknownArgs: tool.refuseUnknownArgs,
		mcpServerName: tool.mcpServerName,
		mcpToolName: tool.mcpToolName,
		mcpReadOnlyHint: tool.mcpReadOnlyHint,
		// Forwarded so MCP tools renamed by the digit-keeping mint keep honoring
		// legacy `deny`/`prompt` policies; RegisteredToolAdapter re-exposes it.
		legacyName: tool.legacyName,
		sourcePath,
		execute: (toolCallId, params, signal, onUpdate, ctx) =>
			tool.execute(toolCallId, params, onUpdate, createCustomToolContext(ctx), signal),
		onSession: tool.onSession ? (event, ctx) => tool.onSession?.(event, createCustomToolContext(ctx)) : undefined,
		renderCall: tool.renderCall,
		renderResult: tool.renderResult
			? (result, options, theme) =>
					tool.renderResult?.(
						result,
						{ expanded: options.expanded, isPartial: options.isPartial, spinnerFrame: options.spinnerFrame },
						theme,
					)
			: undefined,
		[TOOL_DEFINITION_MARKER]: true,
	};
	return definition;
}

/**
 * Source id of one cwd's file custom tools extension. Distinct from `<inline-N>` so a
 * suspended generation never matches a child runner's own inline source in `followSuspension`.
 */
function customToolsSourceId(scopeKey: string): string {
	return `<custom-tools:${scopeKey}>`;
}

/** One cwd's discovered custom tools as an extension factory; `undefined` when it has none. */
function createFileCustomToolsExtension(loaded: readonly LoadedCustomTool[]): ExtensionFactory | undefined {
	if (loaded.length === 0) return undefined;
	const sourcePaths = new Map<string, string>();
	for (const entry of loaded) {
		if (isFilesystemSourcePath(entry.resolvedPath)) sourcePaths.set(entry.tool.name, entry.resolvedPath);
	}
	return createCustomToolsExtension(
		loaded.map(entry => entry.tool),
		sourcePaths,
	);
}

function createCustomToolsExtension(tools: CustomTool[], sourcePaths?: ReadonlyMap<string, string>): ExtensionFactory {
	const uniqueTools = deduplicateMCPToolsByName(tools);
	return api => {
		for (const tool of uniqueTools) {
			api.registerTool(customToolToDefinition(tool, sourcePaths?.get(tool.name)));
		}

		const runOnSession = async (event: CustomToolSessionEvent, ctx: ExtensionContext) => {
			for (const tool of uniqueTools) {
				if (!tool.onSession) continue;
				try {
					await tool.onSession(event, createCustomToolContext(ctx));
				} catch (err) {
					logger.warn("Custom tool onSession error", { tool: tool.name, error: String(err) });
				}
			}
		};

		api.on("session_start", async (_event, ctx) =>
			runOnSession({ reason: "start", previousSessionFile: undefined }, ctx),
		);
		api.on("session_switch", async (event, ctx) =>
			runOnSession({ reason: "switch", previousSessionFile: event.previousSessionFile }, ctx),
		);
		api.on("session_branch", async (event, ctx) =>
			runOnSession({ reason: "branch", previousSessionFile: event.previousSessionFile }, ctx),
		);
		api.on("session_tree", async (_event, ctx) =>
			runOnSession({ reason: "tree", previousSessionFile: undefined }, ctx),
		);
		api.on("session_shutdown", async (_event, ctx) =>
			runOnSession({ reason: "shutdown", previousSessionFile: undefined }, ctx),
		);
		api.on("auto_compaction_start", async (event, ctx) =>
			runOnSession({ reason: "auto_compaction_start", trigger: event.reason, action: event.action }, ctx),
		);
		api.on("auto_compaction_end", async (event, ctx) =>
			runOnSession(
				{
					reason: "auto_compaction_end",
					action: event.action,
					result: event.result,
					aborted: event.aborted,
					willRetry: event.willRetry,
					errorMessage: event.errorMessage,
				},
				ctx,
			),
		);
		api.on("auto_retry_start", async (event, ctx) =>
			runOnSession(
				{
					reason: "auto_retry_start",
					attempt: event.attempt,
					maxAttempts: event.maxAttempts,
					delayMs: event.delayMs,
					errorMessage: event.errorMessage,
					errorId: event.errorId,
				},
				ctx,
			),
		);
		api.on("auto_retry_end", async (event, ctx) =>
			runOnSession(
				{
					reason: "auto_retry_end",
					success: event.success,
					attempt: event.attempt,
					finalError: event.finalError,
					retryErrors: event.retryErrors,
				},
				ctx,
			),
		);
		api.on("ttsr_triggered", async (event, ctx) =>
			runOnSession({ reason: "ttsr_triggered", rules: event.rules }, ctx),
		);
		api.on("todo_reminder", async (event, ctx) =>
			runOnSession(
				{
					reason: "todo_reminder",
					todos: event.todos,
					attempt: event.attempt,
					maxAttempts: event.maxAttempts,
				},
				ctx,
			),
		);
	};
}

// Factory

/**
 * Build LoadedCustomCommand entries for all MCP prompts across connected servers.
 * These are re-created whenever prompts change (setOnPromptsChanged callback).
 */
function buildMCPPromptCommands(manager: MCPManager): LoadedCustomCommand[] {
	const commands: LoadedCustomCommand[] = [];
	for (const serverName of manager.getConnectedServers()) {
		const prompts = manager.getServerPrompts(serverName);
		if (!prompts?.length) continue;
		for (const prompt of prompts) {
			const commandName = `${serverName}:${prompt.name}`;
			commands.push({
				path: `mcp:${commandName}`,
				resolvedPath: `mcp:${commandName}`,
				source: "bundled",
				command: {
					name: commandName,
					description: prompt.description ?? `MCP prompt from ${serverName}`,
					async execute(args, ctx) {
						const promptArgs = mapPromptArguments(prompt.arguments, args);
						// The server may ask the user while it builds the prompt.
						const result = await manager.executePrompt(serverName, prompt.name, promptArgs, {
							signal: ctx.signal,
							elicit: elicitHandler(ctx),
						});
						if (!result) return "";
						const parts: string[] = [];
						for (const msg of result.messages) {
							const contentItems = Array.isArray(msg.content) ? msg.content : [msg.content];
							for (const item of contentItems) {
								if (item.type === "text") {
									parts.push(item.text);
								} else if (item.type === "resource") {
									const resource = item.resource;
									if (resource.text) parts.push(resource.text);
								}
							}
						}
						return parts.join("\n\n");
					},
				},
			});
		}
	}
	return commands;
}

export const DISKLESS_SESSION_OPTIONS = {
	disableExtensionDiscovery: true,
	noContextFiles: true,
	skills: [],
	rules: [],
	promptTemplates: [],
	slashCommands: [],
	enableMCP: false,
	enableLsp: false,
	fileMentions: false,
} satisfies CreateAgentSessionOptions;

/**
 * Create an AgentSession with the specified options.
 *
 * @example
 * ```typescript
 * // Minimal - uses defaults
 * const { session } = await createAgentSession();
 *
 * // With explicit model
 * import { ThinkingLevel } from '@oh-my-pi/pi-agent-core';
 * import { getBundledModel } from '@oh-my-pi/pi-catalog/models';
 * const { session } = await createAgentSession({
 *   model: getBundledModel('anthropic', 'claude-opus-4-5'),
 *   thinkingLevel: ThinkingLevel.High,
 * });
 *
 * // Continue previous session
 * const { session, modelFallbackMessage } = await createAgentSession({
 *   continueSession: true,
 * });
 *
 * // Full control
 * const { session } = await createAgentSession({
 *   model: myModel,
 *   getApiKey: async () => Bun.env.MY_KEY,
 *   systemPrompt: ['You are helpful.'],
 *   tools: codingTools({ cwd: getProjectDir() }),
 *   skills: [],
 *   sessionManager: SessionManager.inMemory(),
 * });
 * ```
 */
export async function createAgentSession(requested: CreateAgentSessionOptions = {}): Promise<CreateAgentSessionResult> {
	// LINA: a subagent's session is built here too, where the `lina` entry cannot pass its options.
	// A manager the caller supplies connects what the caller told it to and keeps the session from discovering.
	const enableMCP = requested.mcpManager !== undefined && requested.enableMCP === true;
	const options = discoversFromDisk ? requested : { ...requested, ...DISKLESS_SESSION_OPTIONS, enableMCP };
	registerLocalInferenceApi();
	const extensionRoots = options.extensionRoots?.();
	const explicit = extensionRoots?.explicit ?? options.additionalExtensionPaths ?? [];
	const mode = extensionRoots?.mode ?? (options.disableExtensionDiscovery ? "explicit-only" : "merge");
	return await withOmpExtensionRootScope(explicit, mode, () => createAgentSessionScoped(options));
}

async function createAgentSessionScoped(options: CreateAgentSessionOptions): Promise<CreateAgentSessionResult> {
	if (options.systemPromptTemplate !== undefined && options.customSystemPrompt !== undefined) {
		throw new Error("systemPromptTemplate cannot be combined with a literal custom system prompt");
	}
	const agentRegistry = options.agentRegistry ?? AgentRegistry.global();
	const resolvedAgentId = options.agentId ?? options.parentTaskPrefix ?? MAIN_AGENT_ID;
	// A fresh spawn (`expectedAgentRef: null`) refuses an id another agent holds
	// before it writes anything: the transcript it was handed is then the holder's,
	// and the header rewrites below would land in it.
	if (options.expectedAgentRef === null && !(await freeAgentIdForSpawn(agentRegistry, resolvedAgentId))) {
		throw new AgentIdOwnedError(resolvedAgentId);
	}
	const cwd = options.cwd ?? getProjectDir();
	const agentDir = options.agentDir ?? getAgentDir();
	const eventBus = options.eventBus ?? new EventBus();
	const subagentEventBus = options.subagentEventBus ?? new EventBus();

	const settings = await (options.settings ??
		options.settingsManager ??
		logger.time("settings", Settings.init, { cwd, agentDir }));
	// Discovery provider toggles and process-wide setting effects (theme, request limits, …)
	// follow the newest holder: each top-level session holds both on its settings until disposed,
	// then hands them back to the previous holder. Subagents and helper sessions never take them,
	// so a parent's live edits keep reaching discovery and effects.
	const bindsProcessState = options.bindProcessState !== false && !options.parentTaskPrefix && !options.taskDepth;
	const restoreProviderToggles = bindsProcessState
		? logger.time("initializeWithSettings", initializeWithSettings, settings)
		: undefined;
	const unbindSessionEffects = bindsProcessState ? bindEffects(settings) : undefined;
	// Until the session is handed back (its dispose wrapper then owns the process-state holds
	// and the credential listener), any startup failure below releases them.
	using startupCleanup = new DisposableStack();
	if (restoreProviderToggles) startupCleanup.defer(restoreProviderToggles);
	if (unbindSessionEffects) startupCleanup.defer(unbindSessionEffects);
	// Snapshot this session's effective configured lane onto its invocation scope
	// so startup sub-discovery sees the same complete policy that post-startup
	// reloads and recursively spawned children consume.
	// Inherited child roots stay linked to the owning session; top-level roots
	// use live settings so later discoveries still see scope changes.
	const buildSessionExtensionRoots =
		options.extensionRoots ??
		((): EffectiveExtensionRoots => ({
			explicit: options.additionalExtensionPaths ?? [],
			mode: options.disableExtensionDiscovery ? "explicit-only" : "merge",
			configured: cfgExtensions.get(settings),
			configuredLevel: settings.extensionsSourceLevel(),
		}));
	const extensionRoots = buildSessionExtensionRoots();
	setInvocationConfiguredExtensions(extensionRoots.configured, extensionRoots.configuredLevel);

	// Pin authStorage to modelRegistry.authStorage: ModelRegistry.getApiKey() routes refresh
	// failures through that instance, so any divergent storage handed to the bridge / mcpManager
	// / session would silently miss credential_disabled events.
	let modelRegistry =
		options.modelRegistry ??
		new ModelRegistry(
			options.authStorage ?? (await logger.time("discoverModels", discoverAuthStorage, agentDir, { settings, cwd })),
			path.join(agentDir, "models.yml"),
			{
				settings,
				cacheDbPath: getModelDbPath(agentDir),
			},
		);
	let prewalk = options.prewalk;
	let deferredPrewalk = options.deferredPrewalk;
	// Track whether we internally created the authStorage so we can close it
	// if construction fails before the session takes ownership.
	const ownsAuthStorage = !options.authStorage && !options.modelRegistry;
	const authStorage = modelRegistry.authStorage;
	if (options.authStorage && options.authStorage !== authStorage) {
		throw new Error(
			"options.authStorage and options.modelRegistry.authStorage must be the same instance when both are provided",
		);
	}
	// Subscribe before any getApiKey() call so startup model probes can't fire a
	// credential_disabled event past us. An embedder's constructor handler makes the
	// listener set non-empty from construction, which defeats AuthStorage's no-listener
	// buffer — so we can't rely on it to catch startup events for the extension runner.
	const startupCredentialDisabledEvents: CredentialDisabledEvent[] = [];
	let credentialDisabledTarget: ExtensionRunner | undefined;
	// Set once the session exists; the built-in warning covers disables from then on.
	let credentialNoticeSession: AgentSession | undefined;
	const unsubscribeCredentialDisabled = authStorage.credentials.onDisabled(event => {
		if (credentialNoticeSession) {
			const notice = formatCredentialDisabledNotice(event);
			if (notice) credentialNoticeSession.emitNotice("warning", notice, CREDENTIAL_DISABLED_NOTICE_SOURCE);
		}
		if (credentialDisabledTarget) {
			// Discard return: any handler error is routed through runner.onError listeners.
			void credentialDisabledTarget.emitCredentialDisabled(event);
		} else {
			startupCredentialDisabledEvents.push(event);
		}
	});
	startupCleanup.defer(unsubscribeCredentialDisabled);
	const deferredModelPatterns = Array.isArray(options.modelPattern)
		? options.modelPattern.map(pattern => pattern.trim()).filter(Boolean)
		: options.modelPattern?.trim()
			? [options.modelPattern.trim()]
			: [];
	const hasExplicitModel = options.model !== undefined || deferredModelPatterns.length > 0;
	const hydrateStartupModelCaches =
		options.hydrateStartupModelCaches ?? modelRegistry.createStartupModelCacheHydrator();
	const startStartupModelCacheHydration = (providers?: ReadonlySet<string>) => {
		const hydration = hydrateStartupModelCaches(providers);
		// A worker's owner call may reject before we reach the first reader.
		hydration.catch(() => {});
		return hydration;
	};
	let fullStartupModelCaches: Promise<void> | undefined;
	const hydrateFullStartupModelCaches = () => (fullStartupModelCaches ??= startStartupModelCacheHydration());
	// Start local cache I/O while cwd discovery runs, but wait for the journal
	// before naming resume providers. Unknown or unqualified selectors widen.
	const startupDefaultRole = settings.getModelRole("default");
	const startupProvider = options.model
		? options.hydrateStartupModelCaches && options.model.provider.toLowerCase()
		: !hasExplicitModel && cfgEnabledModels.get(settings).length === 0
			? getStartupModelRoleSelector(startupDefaultRole, settings)?.provider
			: undefined;
	// With a caller-supplied model and no CLI work to reuse, start only the
	// broad pass. In particular, worker mirrors need one owner RPC, not two.
	const startupProviderHydration = startupProvider
		? startStartupModelCacheHydration(new Set([startupProvider]))
		: undefined;
	if (
		!startupProvider &&
		(hasExplicitModel ||
			cfgEnabledModels.get(settings).length > 0 ||
			(startupDefaultRole && startupDefaultRole.trim() !== "default") ||
			!options.sessionManager?.getLeafId())
	) {
		void hydrateFullStartupModelCaches();
	}
	// Kick off workspace tree discovery early. The native workspace scan returns
	// both the rendered-tree input and the AGENTS.md directory-context index, so
	// startup does not perform a second recursive filesystem search. Subagents
	// inherit the parent's resolved values via options.
	const STARTUP_SCAN_DEADLINE_MS = 5000;
	const emptyWorkspaceTree: WorkspaceTree = {
		rootPath: cwd,
		rendered: "",
		truncated: false,
		totalLines: 0,
		agentsMdFiles: [],
	};
	const scanWorkspaceTree = (root: string): Promise<WorkspaceTree> => {
		const scan = logger.time("buildWorkspaceTree", () =>
			buildWorkspaceTree(root, { timeoutMs: STARTUP_SCAN_DEADLINE_MS }),
		);
		scan.catch(() => {});
		return scan;
	};
	// Undefined until needed: enabling `includeWorkspaceTree` mid-session scans
	// on the next prompt rebuild (see rebuildSystemPrompt).
	let workspaceTreePromise: Promise<WorkspaceTree> | undefined = options.workspaceTree
		? Promise.resolve(options.workspaceTree)
		: cfgIncludeWorkspaceTree.get(settings)
			? scanWorkspaceTree(cwd)
			: undefined;
	// Conversation, directory, and transcript epoch the current tree describes.
	// A rebuild after the conversation's cwd changes (`/move`, resuming a
	// session from another project) or a fresh transcript starts (`/clear`,
	// `/new`) rescans so the prompt reflects the tree on disk (e.g. after a
	// branch checkout). Every other rebuild keeps the conversation's own tree,
	// so its cached prompt prefix stays byte-stable: `workspaceTrees` hands a
	// resumed conversation back the scan it was last sent with, even when
	// another conversation rescanned in between. A tree the caller supplied is
	// theirs: it is never replaced by a scan.
	let workspaceTreeConversation: string | undefined;
	let workspaceTreeRoot = path.resolve(cwd);
	let workspaceTreeEpoch = 0;
	const workspaceTrees = new Map<string, { root: string; scan: Promise<WorkspaceTree> }>();
	// Tree from a mid-session scan; supersedes the startup value handed to subagents.
	let lateWorkspaceTree: WorkspaceTree | undefined;

	// Independent discoveries that depend only on cwd/agentDir — kicked off in parallel and awaited
	// at their respective consumer sites. Their work can overlap with model resolution, secret loading,
	// session-context build, tool creation, MCP discovery, and extension discovery.
	const excludeAgentsMd = options.excludeAgentsMd === true;
	const contextFileFilter = <T extends { path: string }>(files: T[]): T[] =>
		excludeAgentsMd ? withoutAgentsMd(files) : files;
	const pinnedContextFiles = options.contextFiles
		? contextFileFilter(options.contextFiles)
		: options.noContextFiles
			? []
			: undefined;
	const contextFilesPromise = pinnedContextFiles
		? Promise.resolve(pinnedContextFiles)
		: logger.time("discoverContextFiles", discoverContextFiles, cwd, agentDir).then(contextFileFilter);
	contextFilesPromise.catch(() => {});
	const resolveRepoContext = async (repoCwd: string) => {
		if (!cfgGitChildRepoDiscovery.get(settings)) return null;
		try {
			return await resolveActiveRepoContext(repoCwd);
		} catch (err) {
			logger.debug("Failed to resolve active repo context", { err: String(err) });
			return null;
		}
	};
	const activeRepoContextPromise = logger.time("resolveActiveRepoContext", resolveRepoContext, cwd);
	activeRepoContextPromise.catch(() => {});
	const promptTemplatesPromise = options.promptTemplates
		? Promise.resolve(options.promptTemplates)
		: logger.time("discoverPromptTemplates", discoverPromptTemplates, cwd, agentDir);
	promptTemplatesPromise.catch(() => {});
	const slashCommandsPromise = options.slashCommands
		? Promise.resolve(options.slashCommands)
		: logger.time("discoverSlashCommands", discoverSlashCommands, cwd);
	slashCommandsPromise.catch(() => {});
	const skillsSettings = cfgSkills.get(settings);
	const disabledExtensionIds = cfgDisabledExtensions.get(settings);
	const discoveredSkillsPromise =
		options.skills === undefined
			? logger.time("discoverSkills", discoverSkills, cwd, agentDir, {
					...skillsSettings,
					disabledExtensions: disabledExtensionIds,
				})
			: undefined;
	discoveredSkillsPromise?.catch(() => {});

	// Agent identity and rule/custom-tool discovery depend only on options/cwd/agentDir;
	// kick off their filesystem scans in parallel with the other independent discoveries.
	const isSubagentSession = (options.taskDepth ?? 0) > 0 || Boolean(options.parentTaskPrefix);
	const agentKind: AgentKind = isSubagentSession ? SUB_AGENT_RULE_NAME : MAIN_AGENT_RULE_NAME;
	// Visuals (Mermaid, SVG figures, table charts) are drawn only in the top-level TUI transcript.
	const tuiTranscript = options.tuiTranscript === true && !isSubagentSession;
	const resolvedAgentName = (options.agentName ?? agentKind).trim().toLowerCase();
	const rawRulesPromise =
		options.rules !== undefined
			? Promise.resolve<{ items: Rule[]; warnings: string[] | undefined }>({
					items: options.rules,
					warnings: undefined,
				})
			: logger.time("discoverTtsrRules", () =>
					loadCapability<Rule>(ruleCapability.id, {
						cwd,
						agentDir,
						disabledExtensions: [...disabledExtensionIds],
					}),
				);
	rawRulesPromise.catch(() => {});
	const customToolPathsPromise =
		options.restrictToolNames === true
			? undefined
			: options.preloadedCustomToolPaths !== undefined
				? Promise.resolve(options.preloadedCustomToolPaths)
				: logger.time("discoverCustomToolPaths", () =>
						discoverCustomToolPaths([], cwd, agentDir, {
							// Explicit-only sessions keep tools of explicit extension roots only, like custom commands.
							ambient: !(options.extensionRoots
								? options.extensionRoots().mode === "explicit-only"
								: options.disableExtensionDiscovery),
						}),
					);
	customToolPathsPromise?.catch(() => {});
	if (
		isBuiltinTaskPlanned(
			{ settings, taskDepth: options.taskDepth, restrictToolNames: options.restrictToolNames },
			options.toolNames,
		)
	) {
		// TaskTool.create joins this scan only if its live cwd/extension scope
		// still matches; the first request never sees a partial agent roster.
		const taskAgents = logger.time("discoverTaskAgents", () =>
			TaskTool.discoverAgents({
				cwd: options.sessionManager?.getCwd() ?? cwd,
				effectiveExtensionRoots: buildSessionExtensionRoots,
			}),
		);
		taskAgents.catch(() => {});
	}

	const sessionManager =
		options.sessionManager ??
		(await logger.time("sessionManager", async () =>
			SessionManager.create(cwd, await SessionManager.getDefaultSessionDirAsync(cwd, agentDir)),
		));
	const configuredDirs = options.additionalDirectories
		? options.additionalDirectories
		: cfgWorkspaceAdditionalDirectories.get(settings);
	if (configuredDirs.length > 0) {
		// Merge with any roots restored from the session header (resume/fork), not replace.
		const existing = sessionManager.getAdditionalDirectories();
		const merged = [...new Set([...existing, ...configuredDirs])];
		await sessionManager.setAdditionalDirectories(merged);
	}
	const providerSessionId = options.providerSessionId ?? sessionManager.getSessionId();
	const taskPromptCacheKey = options.taskPromptCacheKey ?? sessionManager.getHeader()?.taskPromptCacheKey;
	if (taskPromptCacheKey !== undefined) await sessionManager.setTaskPromptCacheKey(taskPromptCacheKey);
	if (options.credentialSourceSessionId) {
		// A revived or resumed child already pins, in its own transcript, the accounts that
		// hold its conversation cache. Inheriting the parent's automatic sticky for those
		// providers would make seedCredentialPins defer to it (a live sticky for another
		// account wins) and cold-miss the child's whole prefix. An explicit parent pin is
		// the user's choice and still reaches the child.
		const ownPins = sessionManager.getCredentialPins();
		modelRegistry.authStorage.sessions.inherit(
			options.credentialSourceSessionId,
			providerSessionId,
			(provider, explicit) => explicit || !ownPins.has(provider),
		);
	}
	// From here on the session resolves every key through its pools; see
	// SessionAccountPoolScope. A startup failure leaves no session to lift them.
	const accountPoolScope = options.oauthAccountPools
		? new SessionAccountPoolScope(modelRegistry.authStorage, options.oauthAccountPools, providerSessionId)
		: undefined;
	if (accountPoolScope) {
		modelRegistry = accountPoolScope.registry(modelRegistry);
		startupCleanup.defer(() => accountPoolScope.release());
	}
	const forkCacheShapeChanged =
		options.model !== undefined ||
		options.modelPattern !== undefined ||
		options.thinkingLevel !== undefined ||
		options.systemPrompt !== undefined ||
		options.systemPromptTemplate !== undefined ||
		options.customSystemPrompt !== undefined ||
		options.appendSystemPrompt !== undefined ||
		options.toolNames !== undefined ||
		options.customTools !== undefined ||
		options.mcpTools !== undefined;
	const inheritedPromptCacheKey =
		forkCacheShapeChanged || taskPromptCacheKey !== undefined
			? undefined
			: sessionManager.getHeader()?.providerPromptCacheKey;
	const providerPromptCacheKey =
		taskPromptCacheKey !== undefined && options.providerPromptCacheKeySource === "fork"
			? undefined
			: (options.providerPromptCacheKey ?? inheritedPromptCacheKey);
	const providerPromptCacheKeySource =
		options.providerPromptCacheKey !== undefined
			? (options.providerPromptCacheKeySource ?? "explicit")
			: providerPromptCacheKey !== undefined
				? "fork"
				: undefined;
	// Startup model *selection* only needs to know whether auth is configured for
	// a candidate's provider — never the resolved key bytes. Use the synchronous,
	// side-effect-free probe (`hasConfiguredAuth`): it refreshes no OAuth tokens,
	// executes no `!command` keys, and issues no auth-broker requests. Resolving the
	// real key here (`getApiKey`) blocks resume on those network paths — a slow or
	// unreachable OAuth/broker endpoint stalls startup for the full ~10s refresh
	// timeout per candidate (observed as a hang in `restoreSessionModel`). The real
	// key is resolved lazily per request via ModelRegistry.resolver.
	const hasModelAuth = (candidate: Model): boolean => modelRegistry.hasConfiguredAuth(candidate);

	const secretKeyDir = options.inheritedSecretKeyDir ?? options.agentDir;
	const secrets = new SessionSecrets(settings, agentDir, () => sessionManager.getCwd(), secretKeyDir);
	startupCleanup.defer(() => secrets.dispose());

	// An abnormal process exit after a non-terminal message tail is durable
	// evidence that the old process can no longer finish that turn. Preserve the
	// partial transcript and append one terminal aborted assistant record before
	// rebuilding runtime context. The helper is idempotent once that record exists.
	let existingBranch = logger.time("getSessionBranch", () => sessionManager.getBranch());
	const interruptedTurnAbort = createInterruptedTurnAbortMessage(existingBranch);
	if (interruptedTurnAbort) {
		for (const result of createInterruptedToolResults(existingBranch)) sessionManager.appendMessage(result);
		sessionManager.appendMessage(interruptedTurnAbort);
		existingBranch = logger.time("getRecoveredSessionBranch", () => sessionManager.getBranch());
	}
	let existingSession = logger.time("loadSessionContext", () => sessionManager.buildSessionContext());
	await secrets.load(existingBranch, options.inheritedNamedSecrets);
	const hasExistingSession = existingBranch.length > 0;
	const hasThinkingEntry = existingBranch.some(entry => entry.type === "thinking_level_change");
	const hasServiceTierEntry = existingBranch.some(entry => entry.type === "service_tier_change");

	// Saved model selectors use exact provider lookup, unlike configured model
	// patterns, which can also be raw aggregator IDs or resolve through aliases.
	const sessionModelStrings =
		!hasExplicitModel && hasExistingSession
			? getRestorableSessionModels(existingSession.models, sessionManager.getLastModelChangeRole())
			: [];
	const modelMatchPreferences = getModelMatchPreferences(settings);
	const defaultRoleValue = settings.getModelRole("default");
	const hasModelScope = cfgEnabledModels.get(settings).length > 0;
	const defaultSelector =
		!hasExplicitModel && !hasModelScope ? getStartupModelRoleSelector(defaultRoleValue, settings) : undefined;
	if (options.model) {
		if (startupProviderHydration) await startupProviderHydration;
	} else if (hasModelScope || hasExplicitModel || fullStartupModelCaches) {
		await hydrateFullStartupModelCaches();
	} else {
		const providers = new Set<string>();
		if (defaultSelector) providers.add(defaultSelector.provider);
		let needsFullCatalog = false;
		for (const selector of sessionModelStrings) {
			const provider = modelSelectorProviderHint(selector);
			if (provider) providers.add(provider);
			else needsFullCatalog = true;
		}
		if (needsFullCatalog) {
			await hydrateFullStartupModelCaches();
		} else {
			if (startupProvider) providers.delete(startupProvider);
			await Promise.all([
				startupProviderHydration,
				providers.size > 0 ? hydrateStartupModelCaches(providers) : undefined,
			]);
		}
	}

	let defaultRoleSpec: ResolvedModelRoleValue = {
		model: undefined,
		thinkingLevel: undefined,
		explicitThinkingLevel: false,
		warning: undefined,
	};
	if (!hasExplicitModel && defaultRoleValue && defaultRoleValue.trim() !== "default") {
		const scoped = defaultSelector
			? await tryResolveStartupModelRole(
					defaultSelector,
					modelRegistry,
					modelMatchPreferences,
					hydrateFullStartupModelCaches,
				)
			: undefined;
		// A path-scoped allow-list can change during hydration. A narrow
		// match was made in an open pool, so it cannot decide the restricted role.
		if (scoped && cfgEnabledModels.get(settings).length === 0) {
			defaultRoleSpec = scoped;
		} else {
			const allowedModels = await logger.time("resolveAllowedModels", async () => {
				await hydrateFullStartupModelCaches();
				return resolveAllowedModels(modelRegistry, settings, modelMatchPreferences);
			});
			defaultRoleSpec = logger.time("resolveDefaultModelRole", () =>
				resolveModelRoleValue(defaultRoleValue, allowedModels, {
					settings,
					matchPreferences: modelMatchPreferences,
				}),
			);
		}
	}
	let model = options.model;
	let modelFallbackMessage: string | undefined;
	let initialRetryFallback: InitialRetryFallbackState | undefined;
	let modelPatternRetryFallbackRole: string | undefined;
	let restoredSessionModelIndex = -1;
	let restoredSessionThinkingLevel: ConfiguredThinkingLevel | undefined;
	if (!hasExplicitModel && !model && sessionModelStrings.length > 0) {
		logger.time("restoreSessionModel", () => {
			let failedSessionModel: string | undefined;
			for (let i = 0; i < sessionModelStrings.length; i++) {
				const sessionModelStr = sessionModelStrings[i];
				const restored = resolveSessionModelSelector(modelRegistry, sessionModelStr);
				if (restored) {
					model = restored.model;
					restoredSessionModelIndex = i;
					restoredSessionThinkingLevel = restored.thinkingLevel;
					break;
				}
				failedSessionModel ??= sessionModelStr;
			}
			if (failedSessionModel) {
				modelFallbackMessage = `Could not restore model ${failedSessionModel}`;
			}
		});
	}

	// If still no model, try settings default.
	// Skip settings fallback when an explicit model was requested.
	if (!hasExplicitModel && !model && defaultRoleSpec.model) {
		const settingsDefaultModel = defaultRoleSpec.model;
		logger.time("resolveSettingsDefaultModel", () => {
			// defaultRoleSpec.model already comes from modelRegistry.getAvailable(),
			// so re-validating auth here just repeats the expensive lookup path.
			model = settingsDefaultModel;
		});
	}

	const taskDepth = options.taskDepth ?? 0;

	// Resolves the session/agent thinking level using the same precedence we
	// apply at startup: explicit option → persisted session entry → restored
	// model selector suffix → default role's explicit selector → selected
	// model's defaultLevel → global settings default. A global `auto` is always
	// an explicit user choice (the setting defaults to a concrete level), so it
	// outranks the model's defaultLevel. Run again after extension role reclaim
	// so the final model's own defaults aren't masked by an earlier fallback
	// model's.
	const pickInitialThinkingLevel = (selectedModel: Model | undefined): ConfiguredThinkingLevel | undefined => {
		let level = options.thinkingLevel;
		if (level === undefined && hasExistingSession && hasThinkingEntry) {
			level =
				parseConfiguredThinkingLevel(existingSession.configuredThinkingLevel) ??
				parseThinkingLevel(existingSession.thinkingLevel);
		}
		if (level === undefined && !hasThinkingEntry && restoredSessionThinkingLevel !== undefined) {
			level = restoredSessionThinkingLevel;
		}
		if (level !== undefined) return level;
		const roleLevel =
			!hasExplicitModel && !hasThinkingEntry && defaultRoleSpec.explicitThinkingLevel
				? defaultRoleSpec.thinkingLevel
				: undefined;
		return newSessionThinkingLevel(
			selectedModel,
			roleLevel,
			parseConfiguredThinkingLevel(cfgDefaultThinkingLevel.get(settings)),
		);
	};
	let thinkingLevel = pickInitialThinkingLevel(model);
	let autoThinking = thinkingLevel === AUTO_THINKING;
	// Concrete level the agent/session start with. With `auto` this is the
	// provisional level shown until the first per-turn classification resolves;
	// `auto` itself stays a session-only concept handled by AgentSession.
	let effectiveThinkingLevel: ThinkingLevel | undefined = concreteThinkingLevel(thinkingLevel);
	if (model) {
		const resolvedModel = model;
		effectiveThinkingLevel = logger.time("resolveThinkingLevelForModel", () =>
			resolveConfiguredThinkingLevel(resolvedModel, thinkingLevel),
		);
	}

	// The terminal host can finish the catalog after paint on an ordinary
	// fresh launch. Other hosts and startup code that can list models keep
	// their complete offline snapshot before tool construction.
	const canDeferModelCaches =
		options.deferStartupModelCacheHydration === true &&
		options.hasUI === true &&
		options.modelRegistry !== undefined &&
		options.preloadedExtensions?.extensions.length === 0 &&
		options.preloadedExtensions.runtime.pendingProviderRegistrations.length === 0 &&
		!options.deferredExtensionPaths?.length &&
		!options.extensions?.length &&
		!options.customTools?.length &&
		!hasExistingSession &&
		!fullStartupModelCaches &&
		model !== undefined &&
		!hasModelScope &&
		!options.scopedModels?.length &&
		!deferredPrewalk &&
		!autoThinking &&
		!modelRegistry.hasLazyRuntimeMetadata(model.provider) &&
		!modelGrantAdvertisementNeedsCatalog(settings);
	const startupCatalog = (async () => {
		if (canDeferModelCaches) {
			const revision = settings.revision;
			const generation = authStorage.credentials.generation;
			const noNativeJudge = await logger.time("modelRegistry:ruleOutNativeJudge", () =>
				modelRegistry.canRuleOutNativeJudgeAtStartup(isJudgmentApi),
			);
			if (noNativeJudge) {
				return { revision, generation };
			}
		}
		await hydrateFullStartupModelCaches();
		return undefined;
	})();
	startupCatalog.catch(() => {});

	// Re-derives the thinking level whenever startup settles on a different
	// model than the one (possibly none) the level above was resolved against,
	// so the settings default is clamped to the model's actual effort ladder.
	const adoptThinkingForModel = (selectedModel: Model): void => {
		thinkingLevel = pickInitialThinkingLevel(selectedModel);
		autoThinking = thinkingLevel === AUTO_THINKING;
		effectiveThinkingLevel = logger.time("resolveThinkingLevelForModel", () =>
			resolveConfiguredThinkingLevel(selectedModel, thinkingLevel),
		);
	};

	let skills: Skill[];
	let skillWarnings: SkillWarning[];
	if (options.skills !== undefined) {
		skills = options.skills;
		skillWarnings = [];
	} else {
		const discovered = await (discoveredSkillsPromise ?? Promise.resolve({ skills: [], warnings: [] }));
		skills = discovered.skills;
		skillWarnings = discovered.warnings;
	}

	// Bucket discovered rules in one pass.
	const discovered = await (async () => {
		const rulesResult = await rawRulesPromise;
		const { rulebookRules, alwaysApplyRules } = bucketRules(rulesResult.items, undefined, {
			agentName: resolvedAgentName,
		});
		return { rulebookRules, alwaysApplyRules, allRules: rulesResult.items };
	})();
	const { allRules } = discovered;
	// Mutable so the mid-session prompt rebuild (on /clear and /new) can re-discover
	// rules from disk, mirroring the context-file refresh below (issue #10940).
	// Rebuilding alone preserves injection state; a new transcript resets it.
	let rulebookRules = discovered.rulebookRules;
	let alwaysApplyRules = discovered.alwaysApplyRules;

	// Resolve contextFiles up-front (it's needed before tool creation). The
	// workspace tree scan is slow on large repos and we MUST NOT block startup on
	// it. On timeout we forward `undefined` to ToolSession; buildSystemPromptInternal
	// will re-race the same promise through its own withDeadline path. Background
	// work continues so caches still warm.
	const raceWithDeadline = async <T>(name: string, work: Promise<T>): Promise<T | undefined> => {
		let timedOut = false;
		const deadline = Promise.withResolvers<undefined>();
		// Cleared once the race settles: a pending timer would keep this whole startup
		// scope (settings, session, registries) reachable for the full deadline.
		const timer = setTimeout(() => {
			timedOut = true;
			deadline.resolve(undefined);
		}, STARTUP_SCAN_DEADLINE_MS);
		let result: T | undefined;
		try {
			result = await Promise.race([work, deadline.promise]);
		} finally {
			clearTimeout(timer);
		}
		if (timedOut) {
			logger.warn("Startup scan exceeded deadline; deferring to system prompt fallback", {
				name,
				timeoutMs: STARTUP_SCAN_DEADLINE_MS,
				cwd,
			});
		}
		return result;
	};
	const [initialContextFiles, resolvedWorkspaceTree, initialActiveRepoContext] = await Promise.all([
		contextFilesPromise,
		raceWithDeadline("buildWorkspaceTree", workspaceTreePromise ?? Promise.resolve(emptyWorkspaceTree)),
		activeRepoContextPromise,
	]);
	let contextFiles = initialContextFiles;

	let agent: Agent;
	const effectiveGetApiKey =
		options.getApiKey ?? (requestModel => modelRegistry.resolver(requestModel, agent.sessionId));
	let session!: AgentSession;
	let hasSession = false;
	let hasRegistered = false;
	const restrictToolNames = options.restrictToolNames === true;
	// Unrestricted sessions always admit extension tools; restricted ones only on opt-in.
	const allowRestrictedExtensionTools = restrictToolNames && options.allowRestrictedExtensionTools === true;
	const admitsExtensionTools = !restrictToolNames || allowRestrictedExtensionTools;
	// The session tree shares one cost gate: a subagent is given its parent's; a root
	// session owns one that follows its session file. Read it per request, so a request
	// lands on the gate of the session file it was sent for.
	const currentCostGate = (): CostGateApi | undefined => session?.costGate ?? options.costGate;
	const enableLsp = options.enableLsp ?? !restrictToolNames;
	const lspReadOnly = options.lspReadOnly ?? restrictToolNames;
	// Every root owns its jobs and delivery sinks, even when another root is live.
	// Children use the exact manager passed by their parent; the singleton remains
	// only a legacy pointer to whichever root first installed it, never a routing fallback.
	const asyncJobManager = !options.parentTaskPrefix
		? new AsyncJobManager({
				maxRunningJobs: () => Math.min(100, cfgAsyncMaxJobs.get(settings)),
			})
		: undefined;
	const scopedAsyncJobManager = asyncJobManager ?? options.asyncJobManager;

	const resolvedAgentDisplayName = options.agentDisplayName ?? agentKind;
	let registeredAgentRef: AgentRef | undefined;
	/**
	 * Forget the agent ref on teardown — unless it is a retained terminal ref.
	 * Parking disposes the session but keeps the ref addressable (history://,
	 * revive); a hard kill leaves it as a terminal `aborted` tombstone. Both are
	 * detached (session === null) by the time dispose runs, per the AgentRef
	 * invariant, so preserving them never keeps a disposed session reachable — an
	 * aborted ref that still holds a live session is a bug and is unregistered
	 * rather than handed to ensureLive. Only process teardown / a plain release
	 * unregisters.
	 */
	const unregisterUnlessParked = (): void => {
		const ref = registeredAgentRef;
		if (!ref || agentRegistry.get(resolvedAgentId) !== ref) return;
		if (ref.status === "parked" || (ref.status === "aborted" && !ref.session)) return;
		if (AgentLifecycleManager.global().isParking(resolvedAgentId, ref)) return;
		agentRegistry.unregister(resolvedAgentId, ref);
	};
	const evalKernelOwnerId = `agent-session:${Snowflake.next()}`;

	try {
		const getActiveModelString = (): string | undefined => {
			const activeModel = agent?.state.model;
			if (activeModel) return formatModelStringWithRouting(activeModel);
			if (model) return formatModelStringWithRouting(model);
			return undefined;
		};
		// Per-path mutation counter shared across edit/write tools. Late-diagnostics
		// entries capture it at fetch time and are dropped at injection if a newer
		// mutation (any tool) bumped it in the meantime.
		const fileMutationVersions = new Map<string, number>();
		const disposeCallbacks = new Set<() => void>();
		const activeToolNames = new Set<string>();
		const toolRegistry = new Map<string, Tool & Pick<ToolDefinition, "defaultInactive">>();
		const setActiveToolNames = (names: Iterable<string>): void => {
			activeToolNames.clear();
			for (const name of names) {
				activeToolNames.add(name);
			}
		};
		const toolSession: ToolSession = {
			get cwd() {
				return sessionManager.getCwd();
			},
			effectiveExtensionRoots: buildSessionExtensionRoots,
			get costGate() {
				return currentCostGate();
			},
			isToolActive: name => activeToolNames.has(name),
			setActiveToolNames,
			toolRegistry,
			hasUI: options.hasUI ?? false,
			canPromptUser: options.interactivePrompts ?? options.hasUI ?? false,
			advertiseHeadlessAsk: options.advertiseHeadlessAsk,
			settingsApproval: options.settingsApproval === true && !isSubagentSession,
			tuiTranscript,
			// Explicit resolvers retain their existing pass-through contract. Ordinary
			// sessions inherit stored affinity into the child's own provider session.
			getApiKey: options.getApiKey,
			getCredentialSourceSessionId: options.getApiKey ? undefined : () => agent.sessionId,
			obfuscate: text => secrets.obfuscator?.obfuscate(text) ?? text,
			get additionalDirectories() {
				return sessionManager.getAdditionalDirectories();
			},
			enableLsp,
			lspReadOnly,
			enableIrc: restrictToolNames ? false : options.enableIrc,
			/**
			 * Frozen at the last system-prompt rebuild: a mid-session `/skillful`
			 * toggle rides the next turn's notice, never the tool prefix. The
			 * snapshot belongs to `SessionTools` (owner of the rebuild lifecycle);
			 * before SessionTools exists this defaults to the startup settings.
			 */
			get skillHintVisible() {
				return (
					session?.getSkillHintVisible() ??
					(cfgSkillful.get(settings) === true && (session?.skills ?? skills).length > 0)
				);
			},
			/** `find` hints frozen with the primary prompt; see `SessionTools.findHintVisible`. */
			get findHintVisible() {
				return session?.getFindHintVisible();
			},
			restrictToolNames,
			allowRestrictedExtensionTools,
			get hasEditTool() {
				if (options.hasEditTool !== undefined) return options.hasEditTool;
				const requestedToolNames = options.toolNames ? normalizeToolNames(options.toolNames) : undefined;
				return restrictToolNames
					? requestedToolNames?.includes("edit") === true
					: !requestedToolNames || requestedToolNames.includes("edit");
			},
			skipPythonPreflight: options.skipPythonPreflight,
			contextFiles,
			noContextFiles: options.noContextFiles,
			get workspaceTree() {
				return lateWorkspaceTree ?? resolvedWorkspaceTree;
			},
			get skills() {
				return session?.skills ?? skills;
			},
			get hiddenSkillNames() {
				return session?.hiddenSkillNames;
			},
			refreshSkills: () => session.reloadSkills(),
			skillRediscoveryHost: () => session.skillRediscoveryHost(),
			rules: allRules,
			activeRules: [...rulebookRules, ...alwaysApplyRules],
			eventBus,
			subagentEventBus,
			outputSchema: options.outputSchema,
			outputSchemaMode: options.outputSchemaMode,
			requireYieldTool: options.requireYieldTool,
			get prewalkArmed() {
				return prewalk !== undefined || deferredPrewalk !== undefined;
			},
			taskDepth: options.taskDepth ?? 0,
			tanFork: options.tanFork === true,
			getSessionFile: () => sessionManager.getSessionFile() ?? null,
			sessionManager,
			getSessionId: () => sessionManager.getSessionId?.() ?? null,
			getRootSessionId: () => options.rootSessionId,
			isDisposed: () => session?.isDisposed ?? false,
			getAgentId: () => resolvedAgentId,
			getAgentSession: () => session,
			getPromptCacheKey: () => {
				if (!session) return undefined;
				const model = session.agent.state.model;
				if (!model) return undefined;
				return session.getPromptCacheKeyForModel(model) ?? session.agent.sessionId;
			},
			getPromptCacheEntry: () => session?.promptCacheEntry,
			hasWakeAfterTurn: () => session?.hasWakeAfterTurn() ?? false,
			getToolByName: name => session?.getToolByName(name),
			getToolForEvalBridge: name => session?.getToolForEvalBridge(name),
			agentRegistry,
			// The global lifecycle releases through AgentRegistry.global(); wiring it
			// onto a caller-supplied registry would report a cancel while releasing an
			// unrelated global ref. With no lifecycle, explicit cancellation falls back to
			// dispose + unregister on the session's own registry.
			agentLifecycle: options.agentRegistry ? undefined : () => AgentLifecycleManager.global(),
			getSessionSpawns: () => options.spawns ?? "*",
			hostedSubagents: options.hostedSubagents,
			getSessionAgents: () => session?.getSessionAgents() ?? [],
			getNamedSecrets: () => (secrets.enabled ? (secrets.obfuscator?.getNamedSecrets() ?? []) : []),
			secretKeyDir,
			advertisedSessionAgents: () => session?.getAdvertisedSessionAgents() ?? [],
			advertisedPerCallModel: () => session?.getAdvertisedPerCallModel(),
			getModelString: () => (hasExplicitModel && model ? formatModelStringWithRouting(model) : undefined),
			getActiveModelString,
			getActiveModel: () => agent?.state.model ?? model,
			getServiceTierByFamily: () => session?.serviceTierByFamily,
			getImageAttachments: () => session?.getImageAttachments() ?? [],
			getPlanModeState: () => session?.getPlanModeState(),
			getPlanReferencePath: () => session?.getPlanReferencePath() ?? "local://PLAN.md",
			getUsageStatistics: () => sessionManager.getUsageStatistics(),
			recordEvalSubagentUsage: output => sessionManager.recordEvalSubagentOutput(output),
			getClientBridge: () => session?.clientBridge,
			emitBeforeSubagentSpawn: (event, signal) =>
				session?.extensionRunner?.emitBeforeSubagentSpawn(event, signal) ?? Promise.resolve(undefined),
			queueDeferredDiagnostics: () => {},
			openAsyncNotify: job => session?.openAsyncNotify(job) ?? (() => {}),
			queueServiceNotify: entry => session?.queueServiceNotify(entry),
			registerDisposeCallback: callback => {
				disposeCallbacks.add(callback);
				return () => disposeCallbacks.delete(callback);
			},
			registerSessionChangeCallback: callback => session?.registerSessionChangeCallback(callback),
			bumpFileMutationVersion: path => {
				const next = (fileMutationVersions.get(path) ?? 0) + 1;
				fileMutationVersions.set(path, next);
				return next;
			},
			getFileMutationVersion: path => fileMutationVersions.get(path) ?? 0,
			getTodoPhases: () => session.getTodoPhases(),
			setTodoPhases: phases => session.setTodoPhases(phases),
			commitTodoPhases: phases => session.commitTodoPhases(phases),
			applyTodoChange: (change, commit, signal) => session.applyTodoChange(change, commit, signal),
			getWorkPoolYieldItems: () => session?.getWorkPoolYieldItems() ?? [],
			setWorkPoolYieldItems: items => session.setWorkPoolYieldItems(items),
			getToolChoiceQueue: () => session.toolChoiceQueue,
			buildToolChoice: name => {
				const m = session.model;
				return m ? buildNamedToolChoice(name, m) : undefined;
			},
			steer: msg =>
				session.agent.steer({
					role: "custom",
					customType: msg.customType,
					content: msg.content,
					display: false,
					details: msg.details,
					attribution: "agent",
					timestamp: Date.now(),
				}),
			peekQueueInvoker: () => session.peekQueueInvoker(),
			peekPendingInvoker: () => session.peekPendingInvoker(),
			clearPendingInvokers: () => session.clearPendingInvokers(),
			allocateOutputArtifact: async () => {
				try {
					return await sessionManager.allocateArtifactPath();
				} catch {
					return {};
				}
			},
			getArtifactManager: () => sessionManager.getArtifactManager(),
			settings,
			authStorage,
			modelRegistry,
			getTelemetry: () => agent?.telemetry,
			// Tools and nested subagents use this root's manager, never another root's singleton.
			asyncJobManager: scopedAsyncJobManager,
		};

		const getArtifactsDir = () => sessionManager.getArtifactsDir();
		if (!options.parentTaskPrefix) {
			setActiveSkills(skills);
			setActiveRules([...rulebookRules, ...alwaysApplyRules]);
			if (asyncJobManager && !AsyncJobManager.instance()) AsyncJobManager.setInstance(asyncJobManager);
		}
		const localProtocolOptions = options.localProtocolOptions ?? {
			getArtifactsDir,
			getSessionId: () => sessionManager.getSessionId?.() ?? null,
		};
		if (options.localProtocolOptions && !options.parentTaskPrefix) {
			LocalProtocolHandler.setOverride(options.localProtocolOptions);
		}
		toolSession.getArtifactsDir = getArtifactsDir;
		toolSession.localProtocolOptions = localProtocolOptions;
		toolSession.agentOutputManager = new AgentOutputManager(getArtifactsDir, {
			settings,
			parentPrefix: options.parentTaskPrefix,
			// A subagent's artifacts dir is its root's; its own children are written beside its session file.
			getSessionFile: () => sessionManager.getSessionFile(),
		});

		const nativeJudgeAbsence = await startupCatalog;
		const stillRulesOutNativeJudge = () =>
			nativeJudgeAbsence !== undefined &&
			nativeJudgeAbsence.revision === settings.revision &&
			nativeJudgeAbsence.generation === authStorage.credentials.generation;
		if (!stillRulesOutNativeJudge()) await hydrateFullStartupModelCaches();
		if (!options.modelRegistry) modelRegistry.refreshInBackground();
		// Auto-find normally reads the ordered, cross-provider judge chain.
		// A negative proof makes that read unnecessary, not a later roster fixup.
		await logger.time("createAllTools", createTools, toolSession, options.toolNames);
		const initialBrowserPreludeAvailable = false;

		// Restricted sessions cannot inherit or discover MCP capabilities.
		const enableMCP = !restrictToolNames && (options.enableMCP ?? true);
		const sharedMcp = bindsProcessState ? holdSharedMcp(enableMCP && cfgMcpShared.get(settings)) : undefined;
		if (sharedMcp) {
			disposeCallbacks.add(sharedMcp.release);
			startupCleanup.defer(sharedMcp.release);
		}
		const mcpIdleStopMs = cfgMcpIdleStopMinutes.get(settings) * 60_000;
		let mcpManager: MCPManagerApi | undefined = enableMCP ? options.mcpManager : undefined;
		/** Manager this session created by running discovery (it owns its callbacks); unset when reused. */
		let ownedMcpManager: MCPManager | undefined;
		toolSession.mcpManager = mcpManager;
		toolSession.mcpToolScope = options.mcpToolScope;
		toolSession.syncMCPTools = options.syncMCPTools;
		toolSession.enableMCP = enableMCP;
		const deferMCPDiscoveryForUI = enableMCP && !mcpManager && options.hasUI === true;
		const initialMcpManagerTools: CustomTool[] = [];
		let startDeferredMCPDiscovery: ((liveSession: AgentSession) => Promise<void>) | undefined;
		let startupMcpSuperseded = false;
		/** Startup-deferred discovery in flight; an owned-manager reload waits for it so stale results never land after. */
		let initialMcpDiscovery: Promise<void> | undefined;
		const onMCPStatus = (event: McpConnectionStatusEvent) => {
			if (!options.hasUI || cfgStartupQuiet.get(settings)) return;
			if (event.type === "connecting" && event.serverNames.length === 0) return;
			eventBus.emit(MCP_CONNECTION_STATUS_EVENT_CHANNEL, event);
		};
		const mcpDiscoverOptions = {
			onStatus: onMCPStatus,
			startupTimeoutMs: cfgMcpStartupTimeoutMs.get(settings),
			enableProjectConfig: cfgMcpEnableProjectConfig.get(settings),
			// Always filter Exa - we have native integration
			filterExa: true,
			// Filter browser MCP only when Eval can expose the built-in browser prelude.
			filterBrowser: initialBrowserPreludeAvailable,
			builtinTransforms: resolveMCPTransformContext(settings, {
				evalActive: toolRegistry.has("eval") && activeToolNames.has("eval"),
			}),
			extensionRoots: buildSessionExtensionRoots(),
			allowedServers: cfgMcpAllowedServers.get(settings),
		};
		if (enableMCP && !mcpManager) {
			if (deferMCPDiscoveryForUI) {
				const deferredMCPManager = new MCPManager(cwd, undefined, mcpIdleStopMs);
				ownedMcpManager = deferredMCPManager;
				mcpManager = deferredMCPManager;
				deferredMCPManager.setAuthStorage(authStorage);
				toolSession.mcpManager = deferredMCPManager;

				if (cfgMcpNotifications.get(settings)) {
					deferredMCPManager.setNotificationsEnabled(true);
				}
				startDeferredMCPDiscovery = liveSession => {
					if (initialMcpDiscovery) return initialMcpDiscovery;
					if (startupMcpSuperseded || liveSession.isDisposed) return Promise.resolve();
					// Each configured server's first mount, whether discovery or a later `onToolsChanged`
					// (a slow or retried connect) brings it, is part of this startup, not a change.
					liveSession.setMCPStartupMounts(toolName => deferredMCPManager.isStartupMount(toolName));
					const discovery = (async () => {
						try {
							const mcpResult = await logger.time("discoverAndLoadMCPTools", () =>
								deferredMCPManager.discoverAndConnect({
									...mcpDiscoverOptions,
									enableProjectConfig: cfgMcpEnableProjectConfig.get(settings),
									startup: true,
								}),
							);
							// The session can be torn down while servers are still connecting.
							// Don't resurrect tools on a disposed session, and don't leak the
							// server leases the connect just took.
							if (liveSession.isDisposed) {
								await deferredMCPManager.disconnectAll();
								return;
							}
							applyMCPEnvironment(mcpResult);
							logMCPLoadErrors(mcpResult.errors);
							// Connected MCP tools are
							// enabled and mounted as tool commands right away, so a turn whose
							// wait runs out still carries them.
							await liveSession.refreshMCPTools(mcpResult.tools);
							// Discovery returns after the startup window while slower servers keep
							// connecting. Give them the first turn's wait budget, then publish the
							// final snapshot so that turn's prompt carries their instructions too.
							await deferredMCPManager.waitForStartup(MCP_DISCOVERY_TURN_WAIT_MS);
							if (liveSession.isDisposed) return;
							await liveSession.refreshMCPTools(deferredMCPManager.getTools());
						} catch (error) {
							logger.error("MCP tool load failed", {
								path: ".mcp.json",
								error: error instanceof Error ? error.message : String(error),
							});
						}
					})();
					initialMcpDiscovery = discovery;
					return discovery;
				};
			} else {
				const mcpResult = await logger.time("discoverAndLoadMCPTools", discoverAndLoadMCPTools, cwd, {
					...mcpDiscoverOptions,
					idleStopMs: mcpIdleStopMs,
					authStorage,
				});
				const discoveredMCPManager = mcpResult.manager;
				// Its servers hold host leases from here on; a startup that fails before a
				// session owns the manager must give them back.
				startupCleanup.defer(() => {
					void discoveredMCPManager.disconnectAll().catch(() => {});
				});
				ownedMcpManager = discoveredMCPManager;
				mcpManager = discoveredMCPManager;
				toolSession.mcpManager = discoveredMCPManager;

				if (cfgMcpNotifications.get(settings)) {
					discoveredMCPManager.setNotificationsEnabled(true);
				}
				applyMCPEnvironment(mcpResult);

				// Log MCP errors
				for (const { path, error } of mcpResult.errors) {
					logger.error("MCP tool load failed", { path, error });
				}

				// MCP tools are LoadedCustomTool, extract the tool property while
				// retaining their origins for initial registry ownership.
				const loadedMcpTools = mcpResult.tools.map(loaded => loaded.tool);
				initialMcpManagerTools.push(...loadedMcpTools);
			}
		}
		// Only top-level sessions own the global MCPManager. Subagents already
		// receive the parent's manager via `options.mcpManager`, and reassigning
		// the singleton to the same value is a no-op — keep the gate explicit
		// to mirror the AsyncJobManager ownership rule.
		if (mcpManager instanceof MCPManager && !options.parentTaskPrefix) MCPManager.setInstance(mcpManager);

		const builtInToolNames = [...toolRegistry.keys()];
		let customToolPaths: ToolPathWithSource[] = [];
		const inlineExtensions: ExtensionFactory[] = [];
		/** The startup cwd's file custom tools; loaded below as that cwd's custom-tool generation. */
		let customToolsFactory: ExtensionFactory | undefined;
		if (!restrictToolNames) {
			// Discover custom tools from `.omp/tools/`, `.claude/tools/`, plugins, etc.
			// Subagents reuse the parent's scan via `preloadedCustomToolPaths` to skip
			// the FS walk, but ALWAYS re-call `loadCustomTools` here so factories bind
			// to THIS session's `CustomToolAPI` (cwd, exec, pushPendingAction, UI).
			// Forwarding the parent's `LoadedCustomTool[]` directly would route tool
			// execution back through the parent — wrong for isolated tasks and for
			// pending-action queueing.
			customToolPaths = await (customToolPathsPromise ?? Promise.resolve<ToolPathWithSource[]>([]));
			if (customToolPaths.length > 0) await hydrateFullStartupModelCaches();
			const customToolsLoadResult = await logger.time("loadCustomTools", () =>
				loadCustomTools(customToolPaths, cwd, builtInToolNames),
			);
			for (const { path, error } of customToolsLoadResult.errors) {
				logger.error("Custom tool load failed", { path, error });
			}
			customToolsFactory = createFileCustomToolsExtension(customToolsLoadResult.tools);

			inlineExtensions.push(...(options.extensions ?? []));
			inlineExtensions.push(...(options.topLevelExtensions ?? []));
			// Discovered MCP tools register through their own extension; the file custom
			// tools stay a separate per-cwd extension so a cwd change can swap them alone.
			if (initialMcpManagerTools.length > 0) {
				inlineExtensions.push(createCustomToolsExtension([...initialMcpManagerTools]));
			}
		}
		// Forward the path list (NOT the loaded tools) to subagents so they
		// re-bind under their own `CustomToolAPI` while skipping the FS scan.
		toolSession.customToolPaths = customToolPaths;

		// Load extensions. Four paths:
		//   1. `preloadedExtensions` (CLI): caller already loaded — reuse the
		//      Extension instances. Shallow-clone `extensions` so the inline
		//      push below cannot mutate the caller's array. `runtime` is shared
		//      so flag values set pre-creation flow into the live session.
		//   2. `preloadedPreparedExtensions` (subagent): caller imported modules;
		//      re-bind their factories to THIS session's ExtensionAPI without
		//      evaluating the same module graph again.
		//   3. `preloadedExtensionPaths`: compatibility fallback for callers that
		//      only have paths; imports and binds them for this session.
		//   4. No preload: run the full session discovery.
		// `disableExtensionDiscovery` is honored implicitly: a caller that set
		// the flag and pre-resolved the result already reflects that choice.
		let extensionPaths: string[];
		let extensionsResult: LoadExtensionsResult;
		if (!restrictToolNames && options.preloadedExtensions) {
			extensionsResult = {
				...options.preloadedExtensions,
				extensions: [...options.preloadedExtensions.extensions],
				preparedExtensions: options.preloadedExtensions.preparedExtensions?.slice(),
			};
			// Capture paths for downstream forwarding; filter inline-factory
			// entries (`<inline-N>`) — those are per-session, not source paths.
			extensionPaths = extensionsResult.extensions.map(ext => ext.resolvedPath).filter(isFilesystemSourcePath);
		} else if (restrictToolNames || options.preloadedPreparedExtensions) {
			// Restricted children retain parent hooks, not ambient discovery, new
			// extension inputs, or parent-bound instances. Their tools are admitted only
			// with `allowRestrictedExtensionTools`.
			const preparedExtensions = options.preloadedPreparedExtensions ?? [];
			// As above, `<inline-N>` source ids are not source paths: a child falling back to
			// this list would try to import them as modules.
			extensionPaths = preparedExtensions
				.filter(prepared => isFilesystemSourcePath(prepared.resolvedPath))
				.map(prepared => prepared.path);
			extensionsResult = await logger.time(
				"bindPreparedExtensions",
				bindPreparedExtensions,
				preparedExtensions,
				cwd,
				eventBus,
			);
			for (const { path, error } of extensionsResult.errors) {
				logger.error("Failed to bind extension", { path, error });
			}
		} else if (options.preloadedExtensionPaths) {
			extensionPaths = options.preloadedExtensionPaths;
			extensionsResult = await logger.time("loadExtensions", loadExtensions, extensionPaths, cwd, eventBus);
			for (const { path, error } of extensionsResult.errors) {
				logger.error("Failed to load extension", { path, error });
			}
		} else {
			extensionPaths = await logger.time("discoverSessionExtensionPaths", () =>
				discoverSessionExtensionPaths(options, cwd, settings),
			);
			extensionsResult = await logger.time("loadExtensions", loadExtensions, extensionPaths, cwd, eventBus);
			for (const { path, error } of extensionsResult.errors) {
				logger.error("Failed to load extension", { path, error });
			}
		}
		// Forward the source-path list (NOT the loaded instances) so subagents
		// rebuild their own session-scoped extensions.
		toolSession.extensionPaths = extensionPaths;

		// Inline source ids must remain stable when caller factories are rebound in
		// child sessions. Start after any prepared inline sources so SDK-provided
		// factories (autoresearch/custom tools) keep the same ids as the parent.
		let nextInlineExtensionIndex = 0;
		for (const extension of extensionsResult.extensions) {
			const match = /^<inline-(\d+)>$/.exec(extension.path);
			if (match) {
				nextInlineExtensionIndex = Math.max(nextInlineExtensionIndex, Number(match[1]) + 1);
			}
		}

		// Load inline extensions from factories. Only caller-provided `extensions` are
		// prepared for child sessions: in-process children (`/tan`, subagents) rebind the
		// factory itself, while worker threads, which cannot import an `<inline-N>` source
		// id, report it instead (see `thread/services/integrations`). `topLevelExtensions`
		// and this session's own autoresearch/custom-tool factories stay with this session.
		const rebindableInlineExtensionCount = options.extensions?.length ?? 0;
		if (inlineExtensions.length > 0) {
			for (let i = 0; i < inlineExtensions.length; i++) {
				const factory = inlineExtensions[i];
				const sourceId = `<inline-${nextInlineExtensionIndex++}>`;
				const loaded = await loadExtensionFromFactory(factory, cwd, eventBus, extensionsResult.runtime, sourceId);
				extensionsResult.extensions.push(loaded);
				if (i < rebindableInlineExtensionCount) {
					extensionsResult.preparedExtensions ??= [];
					extensionsResult.preparedExtensions.push({
						path: sourceId,
						resolvedPath: sourceId,
						factory,
						error: null,
					});
				}
			}
		}
		// File custom tools load per cwd: each cwd this session is scoped to gets one
		// generation (an extension bound to that cwd), and only the session cwd's stays
		// active (see the project-scope reconcile below).
		const customToolGenerations = new Map<
			string,
			{ extension: Extension | undefined; paths: ToolPathWithSource[] }
		>();
		if (!restrictToolNames) {
			const scopeKey = path.resolve(cwd);
			const extension = customToolsFactory
				? await loadExtensionFromFactory(
						customToolsFactory,
						cwd,
						eventBus,
						extensionsResult.runtime,
						customToolsSourceId(scopeKey),
					)
				: undefined;
			if (extension) extensionsResult.extensions.push(extension);
			customToolGenerations.set(scopeKey, { extension, paths: customToolPaths });
		}
		const deferredExtensionPaths = restrictToolNames ? [] : (options.deferredExtensionPaths ?? []);
		// Deferred extensions append to the forwarded lists after the session
		// captured them, so subagents and forks still inherit them.
		if (deferredExtensionPaths.length > 0) extensionsResult.preparedExtensions ??= [];
		toolSession.preparedExtensions = extensionsResult.preparedExtensions;
		// Every extension source this session forwards, suspended ones included: the
		// project-scope reconcile republishes the active subset into the forwarded lists.
		const forwardableExtensionPaths = [...extensionPaths];
		const forwardablePreparedExtensions = new Map(
			(extensionsResult.preparedExtensions ?? []).map(prepared => [prepared.resolvedPath, prepared]),
		);

		// Process provider registrations queued during extension loading.
		// This must happen before the runner is created so that models registered by
		// extensions are available for model selection on session resume / fallback.
		if (!restrictToolNames) {
			const activeExtensionSources = extensionsResult.extensions.map(extension => extension.path);
			modelRegistry.syncExtensionSources(activeExtensionSources);
			modelRegistry.clearSourceRegistrations(new Set(activeExtensionSources));
		}
		if (extensionsResult.runtime.pendingProviderRegistrations.length > 0) {
			for (const { name, config, sourceId } of extensionsResult.runtime.pendingProviderRegistrations) {
				modelRegistry.registerProvider(name, config, sourceId);
			}
			extensionsResult.runtime.pendingProviderRegistrations = [];
		}
		// Hydrate cached runtime (extension) provider catalogs before model
		// resolution. Dynamic-only providers have no synchronous registration side
		// effect, so a cold --model/provider resume must see the same fresh SQLite
		// cache that `omp models find` uses before the online refresh continues in
		// the background.
		await modelRegistry.refreshRuntimeProviders("offline");
		// Online runtime discovery must not steal the event loop from the first UI
		// frame. Explicit deferred model selectors still start it immediately
		// because they await it below; normal UI startup receives a one-shot
		// starter in CreateAgentSessionResult and calls it after mode.init paints.
		let runtimeDiscoveryPromise: Promise<void> | undefined;
		const startRuntimeDiscovery = (): Promise<void> => {
			runtimeDiscoveryPromise ??= modelRegistry.refreshRuntimeProviders().catch(error => {
				logger.warn("runtime provider discovery failed", {
					error: error instanceof Error ? error.message : String(error),
				});
			});
			return runtimeDiscoveryPromise;
		};
		if (!options.hasUI || deferredModelPatterns.length > 0) {
			void startRuntimeDiscovery();
		}

		// Retry session-model candidates now that extension providers are
		// registered. The initial restore runs before extensions load, so a role
		// model supplied by an extension would have either fallen back to the
		// saved default (`restoredSessionModelIndex > 0`) or failed entirely
		// (`restoredSessionModelIndex === -1`, with the settings default or
		// downstream fallback filling `model`). Reclaim it here so resume
		// honors the last active role in either case.
		const sessionRetryLimit = restoredSessionModelIndex >= 0 ? restoredSessionModelIndex : sessionModelStrings.length;
		if (!hasExplicitModel && sessionRetryLimit > 0) {
			const restoreSessionModel = (): boolean => {
				for (let i = 0; i < sessionRetryLimit; i++) {
					const restored = resolveSessionModelSelector(modelRegistry, sessionModelStrings[i]);
					if (restored) {
						const restoredModel = restored.model;
						model = restoredModel;
						modelFallbackMessage = undefined;
						restoredSessionModelIndex = i;
						restoredSessionThinkingLevel = restored.thinkingLevel;
						// Recompute thinking-level from scratch against the reclaimed
						// model: any value derived from the earlier fallback model's
						// `thinking.defaultLevel` must not become sticky.
						adoptThinkingForModel(restoredModel);
						return true;
					}
				}
				return false;
			};
			if (!restoreSessionModel()) {
				// The saved candidates weren't in the static+cached catalog. If any
				// belongs to a discovery-backed provider that hasn't been fetched
				// yet (models.yml `discovery:` or extension `fetchDynamicModels`),
				// trigger a cache-aware, provider-scoped discovery pass and retry
				// before resume silently downgrades to the default role. The
				// registry coalesces this with any matching request already running
				// in the SDK's startup background refresh.
				const candidateProviders = sessionModelDiscoveryProviders(
					modelRegistry,
					sessionModelStrings.slice(0, sessionRetryLimit),
					disabledProviderIds(settings),
				);
				if (candidateProviders.size > 0) {
					// This skips the static reload and all-other-runtime restore
					// performed by `refreshProvider`, so unrelated runtime providers
					// continue independently.
					await logger.time("restoreSessionModelDiscoveryFallback", () =>
						modelRegistry.refreshDiscoverableProviders(candidateProviders, "online-if-uncached"),
					);
					restoreSessionModel();
				}
			}
		}
		// Exhaust persisted candidates (including configured and extension discovery)
		// before permitting a settings-default or first-available substitution.
		if (
			sessionModelStrings.length > 0 &&
			restoredSessionModelIndex < 0 &&
			(!options.hasUI || options.allowSessionModelFallback === false || !cfgRetryModelFallback.get(settings))
		) {
			throw new SessionModelRestoreError(sessionModelStrings[0]);
		}
		// Resolve deferred --model/subagent patterns now that extension models are
		// registered. Use the same CLI resolver as the immediate path so bare role
		// names, exact model names, and provider selectors keep one precedence rule.
		if (!model && deferredModelPatterns.length > 0) {
			// Deferred `--model` patterns almost always failed at the immediate
			// path (main.ts:881) precisely because discovery-backed providers
			// hadn't populated yet. Await the in-flight runtime discovery
			// already kicked off above (stash + reuse avoids a second concurrent
			// `#refreshRuntimeDiscoveries` pass for the same runtime model
			// managers; it resolves instantly when no runtime managers are
			// registered). `refreshRuntimeProviders()` only covers runtime model
			// managers, not config-discovery providers (e.g. user-configured
			// ollama); fall back to a full cache-aware refresh only when the
			// runtime pass didn't surface a match AND config-discovery providers
			// exist to fetch from. By then runtime managers short-circuit on the
			// fresh cache written by the awaited pass, closing the double-fetch
			// window.
			await logger.time("resolveModelDiscoveryDeferredRetry", startRuntimeDiscovery);
			const matchPreferences = getModelMatchPreferences(settings);
			const disabledProviders = new Set(cfgDisabledProviders.get(settings));
			const runtimeResolved = deferredModelPatterns.some(pattern =>
				pattern.split(",").some(selector => {
					const trimmedSelector = selector.trim();
					if (!trimmedSelector) return false;
					const resolved = resolveCliModel({
						cliModel: trimmedSelector,
						modelRegistry,
						settings,
						preferences: matchPreferences,
					});
					// Only a concretely resolved model counts as a runtime match. A role
					// alias that expanded to `configuredPatterns` but resolved no model
					// (its discoverable provider hasn't been fetched yet) must NOT
					// short-circuit the fallback refresh below — otherwise `@role`
					// selectors pointing at discovery-backed models never trigger the
					// fetch and fail with `Model "@role" not found`. A disabled provider
					// is unreachable, so a match on one likewise must not count: otherwise
					// a disabled first selector suppresses the discovery refresh an enabled
					// later selector still needs.
					return resolved.model !== undefined && !disabledProviders.has(resolved.model.provider);
				}),
			);
			if (!runtimeResolved && modelRegistry.getDiscoverableProviders().length > 0) {
				await logger.time("resolveModelDiscoveryFallbackNonRuntime", () =>
					modelRegistry.refresh("online-if-uncached"),
				);
			}
			const allEnabledModels =
				disabledProviders.size === 0
					? modelRegistry.getAll()
					: modelRegistry.getAll().filter(candidate => !disabledProviders.has(candidate.provider));
			const availableModels =
				disabledProviders.size === 0
					? modelRegistry.getAvailable()
					: modelRegistry.getAvailable().filter(candidate => !disabledProviders.has(candidate.provider));
			const expandedModelPatterns = deferredModelPatterns.flatMap(pattern =>
				pattern.split(",").flatMap(selector => {
					const trimmedSelector = selector.trim();
					if (!trimmedSelector) return [];
					const resolved = resolveCliModel({
						cliModel: trimmedSelector,
						modelRegistry,
						settings,
						preferences: matchPreferences,
					});
					if (resolved.configuredPatterns && resolved.configuredPatterns.length > 0) {
						const primaryPatterns: Array<{
							pattern: string;
							retryFallback: InitialRetryFallbackState | undefined;
						}> = resolved.configuredPatterns.map(pattern => ({
							pattern,
							retryFallback: undefined,
						}));
						if (!resolved.configuredRole || !cfgRetryModelFallback.get(settings)) {
							return primaryPatterns;
						}
						const fallbackContext: RetryFallbackResolutionContext = {
							chains: expandDefaultRetryFallbackChains(cfgRetryFallbackChains.get(settings), [
								...Object.keys(settings.getModelRoles()),
								resolved.configuredRole,
							]),
							getModelRole: role => settings.getModelRole(role),
							modelLookup: modelRegistry,
						};
						const originalSelector = resolved.configuredPatterns[0];
						const availableOriginal = parseModelPattern(originalSelector, availableModels, matchPreferences);
						const originalModel =
							availableOriginal.model ??
							parseModelPattern(originalSelector, allEnabledModels, matchPreferences).model;
						const chainKey = resolveRetryFallbackChainKey(
							fallbackContext,
							originalSelector,
							originalModel,
							resolved.configuredRole,
						);
						if (!chainKey) return primaryPatterns;
						const parsedOriginal = parseModelString(originalSelector, {
							allowMaxSuffix: true,
							allowAutoAlias: true,
							isLiteralModelId: (provider, id) => modelRegistry.find(provider, id) !== undefined,
						});
						const retryFallback: InitialRetryFallbackState = {
							role: chainKey,
							originalSelector,
							originalThinkingLevel: parsedOriginal?.thinkingLevel,
						};
						return [
							...primaryPatterns,
							...findRetryFallbackCandidates(fallbackContext, chainKey, originalSelector, originalModel, {
								allowMissingPrimary: true,
							}).map(candidate => ({ pattern: candidate.raw, retryFallback })),
						];
					}
					if (resolved.model) {
						return [
							{
								pattern: formatModelSelectorValue(
									resolved.selector ?? formatModelStringWithRouting(resolved.model),
									resolved.thinkingLevel,
								),
								retryFallback: undefined,
							},
						];
					}
					return resolveConfiguredModelPatterns([trimmedSelector], settings).map(pattern => ({
						pattern,
						retryFallback: undefined,
					}));
				}),
			);
			const resolutionModels = expandedModelPatterns.some(
				({ pattern }) => parseModelPattern(pattern, availableModels, matchPreferences).model,
			)
				? availableModels
				: allEnabledModels;
			let usageFallbackTriggered = false;
			let usageFallbackReason: { from: string; reason: string } | undefined;
			for (let patternIndex = 0; patternIndex < expandedModelPatterns.length; patternIndex += 1) {
				const { pattern, retryFallback } = expandedModelPatterns[patternIndex];
				const primary = parseModelPattern(pattern, resolutionModels, matchPreferences);
				if (!primary.model || (retryFallback && !hasModelAuth(primary.model))) continue;
				let hasUsageFallbackCandidate = false;
				for (
					let candidateIndex = patternIndex + 1;
					candidateIndex < expandedModelPatterns.length;
					candidateIndex += 1
				) {
					const candidate = parseModelPattern(
						expandedModelPatterns[candidateIndex].pattern,
						resolutionModels,
						matchPreferences,
					);
					if (candidate.model && hasModelAuth(candidate.model)) {
						hasUsageFallbackCandidate = true;
						break;
					}
				}
				const usageReservePolicy = cfgRetryUsageReservePolicy.get(settings);
				const modelFallbackEnabled = cfgRetryModelFallback.get(settings);
				if (
					((modelFallbackEnabled && (hasUsageFallbackCandidate || usageFallbackTriggered)) ||
						usageReservePolicy === "fail-closed") &&
					cfgRetryUsageAwareFallback.get(settings)
				) {
					let usageHealth: ModelUsageHealth | undefined;
					try {
						usageHealth = await modelRegistry.authStorage.health.model(primary.model.provider, {
							modelId: primary.model.id,
							baseUrl: primary.model.baseUrl,
							reserveFraction: cfgRetryUsageReservePct.get(settings) / 100,
						});
					} catch (error) {
						logger.debug("Usage-aware model preflight failed open", {
							provider: primary.model.provider,
							model: primary.model.id,
							error: String(error),
						});
					}
					if (usageHealth?.state === "depleted") {
						if (usageReservePolicy === "fail-closed") {
							throw new Error(
								`Usage depleted for ${primary.model.provider}/${primary.model.id}; reserve policy is fail-closed.`,
							);
						}
						if (modelFallbackEnabled) {
							usageFallbackTriggered = true;
							usageFallbackReason ??= {
								from: formatModelSelectorValue(
									formatModelStringWithRouting(primary.model),
									primary.thinkingLevel,
								),
								reason: describeUsageFallback(usageHealth, cfgRetryUsageReservePct.get(settings)),
							};
							continue;
						}
					}
					if (usageHealth?.state === "reserve") {
						if (usageReservePolicy === "fail-closed") {
							throw new Error(
								`Usage reserve reached for ${primary.model.provider}/${primary.model.id}; reserve policy is fail-closed.`,
							);
						}
						if (
							modelFallbackEnabled &&
							(usageReservePolicy === "auto" || (!options.hasUI && !options.deferUsageReserveConfirmation))
						) {
							usageFallbackTriggered = true;
							usageFallbackReason ??= {
								from: formatModelSelectorValue(
									formatModelStringWithRouting(primary.model),
									primary.thinkingLevel,
								),
								reason: describeUsageFallback(usageHealth, cfgRetryUsageReservePct.get(settings)),
							};
							continue;
						}
					}
				}
				let selectedModel = primary.model;
				let selectedThinkingLevel = primary.thinkingLevel;
				let selectedExplicitThinkingLevel = primary.explicitThinkingLevel;
				// A chain entry without its own `:level` suffix inherits the
				// unavailable primary's configured thinking level, matching
				// runtime fallback-chain semantics.
				if (retryFallback && !selectedExplicitThinkingLevel && retryFallback.originalThinkingLevel !== undefined) {
					selectedThinkingLevel = retryFallback.originalThinkingLevel;
					selectedExplicitThinkingLevel = true;
				}
				let authFallbackUsed = false;
				if (options.modelPatternParentFallback) {
					const primaryKey = await modelRegistry.getApiKey(primary.model);
					if (primaryKey !== kNoAuth && !isAuthenticated(primaryKey)) {
						const fallback = parseModelPattern(
							options.modelPatternParentFallback,
							resolutionModels,
							matchPreferences,
						);
						if (fallback.model) {
							const fallbackKey = await modelRegistry.getApiKey(fallback.model);
							if (isAuthenticated(fallbackKey)) {
								selectedModel = fallback.model;
								selectedThinkingLevel = fallback.thinkingLevel;
								selectedExplicitThinkingLevel = fallback.explicitThinkingLevel;
								authFallbackUsed = true;
							}
						}
					}
				}
				if (!authFallbackUsed && options.modelPatternFallbackRole) {
					const primarySelector = formatModelSelectorValue(
						formatModelStringWithRouting(primary.model),
						primary.thinkingLevel,
					);
					const seenSelectors = new Set<string>([primarySelector]);
					const fallbackSelectors: string[] = [];
					for (const fallbackEntry of expandedModelPatterns.slice(patternIndex + 1)) {
						const fallback = parseModelPattern(fallbackEntry.pattern, resolutionModels, matchPreferences);
						if (!fallback.model) continue;
						const fallbackSelector = formatModelSelectorValue(
							formatModelStringWithRouting(fallback.model),
							fallback.thinkingLevel,
						);
						if (seenSelectors.has(fallbackSelector)) continue;
						seenSelectors.add(fallbackSelector);
						fallbackSelectors.push(fallbackSelector);
					}
					if (fallbackSelectors.length === 0) {
						for (const selector of options.modelPatternDefaultFallbackChain ?? []) {
							if (typeof selector !== "string" || seenSelectors.has(selector)) continue;
							seenSelectors.add(selector);
							fallbackSelectors.push(selector);
						}
					}
					if (fallbackSelectors.length > 0 || options.modelPatternDefaultFallbackChain?.length === 0) {
						installRetryFallbackRole(settings, options.modelPatternFallbackRole, {
							primary: primarySelector,
							chain: fallbackSelectors,
						});
						modelPatternRetryFallbackRole = options.modelPatternFallbackRole;
					}
				}
				model = selectedModel;
				initialRetryFallback =
					retryFallback && usageFallbackTriggered ? { ...retryFallback, pinned: true } : retryFallback;
				modelFallbackMessage = undefined;
				if (selectedExplicitThinkingLevel) {
					restoredSessionThinkingLevel = selectedThinkingLevel;
				}
				adoptThinkingForModel(selectedModel);
				if (usageFallbackReason) {
					const target = formatModelSelectorValue(
						formatModelStringWithRouting(selectedModel),
						effectiveThinkingLevel,
					);
					modelFallbackMessage = `Fallback: ${usageFallbackReason.from} -> ${target}\n${usageFallbackReason.reason}`;
				}
				break;
			}
			if (!model) {
				const requested =
					deferredModelPatterns.length === 1
						? `"${deferredModelPatterns[0]}"`
						: `one of ${deferredModelPatterns.map(pattern => `"${pattern}"`).join(", ")}`;
				// A single provider-qualified selector names its closest siblings, the same
				// hint `resolveCliModel` gives before the selector was deferred here.
				const hint =
					deferredModelPatterns.length === 1 ? providerModelHint(deferredModelPatterns[0], allEnabledModels) : "";
				modelFallbackMessage = `Model ${requested} not found${hint ? `.${hint}` : ""}`;
				// A subagent whose own patterns match nothing runs on its parent's model
				// rather than starting with none; the message names the substitution.
				const parentFallback = options.modelPatternParentFallback
					? parseModelPattern(options.modelPatternParentFallback, availableModels, matchPreferences)
					: undefined;
				if (parentFallback?.model) {
					model = parentFallback.model;
					if (parentFallback.explicitThinkingLevel) restoredSessionThinkingLevel = parentFallback.thinkingLevel;
					adoptThinkingForModel(parentFallback.model);
					modelFallbackMessage += `. Using parent model ${parentFallback.model.provider}/${parentFallback.model.id}`;
				}
			}
		}

		// Fall back to first available model with a valid API key, honoring the
		// path-scoped `enabledModels` allow-list when configured. Skip when the
		// user explicitly requested a model via --model that wasn't found.
		if (!model && deferredModelPatterns.length === 0) {
			await hydrateFullStartupModelCaches();
			// Retry the configured default role against the current catalog,
			// setting `model` (+ thinking level) when it resolves. Extension
			// factories register providers AFTER the early `defaultRoleSpec`
			// resolution, and configured discovery providers may still be
			// mid-discovery, so a role pointing at such a model (an openai-compat
			// plugin's `posthog/claude-opus-4-8`, a models.yml `openai-models-list`
			// endpoint) returned `undefined` there. Without this retry the
			// `pickDefaultAvailableModel` fallback below happily replaces the
			// user's configured default with a bundled provider's default whenever
			// a stray `OPENAI_API_KEY`/`ANTHROPIC_API_KEY` is in the environment.
			// (issues #3569, #6162)
			const tryResolveDefaultRole = async (): Promise<boolean> => {
				if (hasExplicitModel) return false;
				// Re-resolve the allowed set: extension factories and discovery
				// refreshes above may have registered models not visible earlier.
				const fallbackCandidates = await resolveAllowedModels(modelRegistry, settings, modelMatchPreferences);
				const reResolvedRoleSpec = resolveModelRoleValue(settings.getModelRole("default"), fallbackCandidates, {
					settings,
					matchPreferences: modelMatchPreferences,
				});
				if (!reResolvedRoleSpec.model) return false;
				defaultRoleSpec = reResolvedRoleSpec;
				const resolvedDefaultModel = reResolvedRoleSpec.model;
				model = resolvedDefaultModel;
				modelFallbackMessage = undefined;
				// Recompute the thinking level against the now-real model.
				// `pickInitialThinkingLevel` closes over `defaultRoleSpec`,
				// so the role's explicit selector (e.g. `:max`) now applies.
				adoptThinkingForModel(resolvedDefaultModel);
				return true;
			};

			const tryResolveDefaultRoleFallback = (fallbackCandidates: Model[]): boolean => {
				const originalSelector = settings.getModelRole("default");
				if (hasExplicitModel || !originalSelector || !cfgRetryModelFallback.get(settings)) return false;
				const chains = expandDefaultRetryFallbackChains(cfgRetryFallbackChains.get(settings), [
					...Object.keys(settings.getModelRoles()),
					"default",
				]);
				// Candidates come only from configured chain entries. Without one,
				// bail before any catalog lookup so the first-paint path never
				// composes the full catalog.
				if (!Object.values(chains).some(chain => Array.isArray(chain) && chain.length > 0)) return false;
				const fallbackContext: RetryFallbackResolutionContext = {
					chains,
					getModelRole: role => settings.getModelRole(role),
					modelLookup: modelRegistry,
				};
				const parsedOriginal = parseModelString(originalSelector, {
					allowMaxSuffix: true,
					allowAutoAlias: true,
					isLiteralModelId: (provider, id) => modelRegistry.find(provider, id) !== undefined,
				});
				// A provider-qualified selector resolves within its provider's
				// catalog; only bare/alias selectors need the full catalog.
				const originalModel = parsedOriginal
					? (modelRegistry.find(parsedOriginal.provider, parsedOriginal.id) ??
						parseModelPattern(
							originalSelector,
							modelRegistry.getProviderModels(parsedOriginal.provider),
							modelMatchPreferences,
						).model)
					: parseModelPattern(originalSelector, modelRegistry.getAll(), modelMatchPreferences).model;
				const chainKey = resolveRetryFallbackChainKey(fallbackContext, originalSelector, originalModel, "default");
				if (!chainKey) return false;
				const retryFallback: InitialRetryFallbackState = {
					role: chainKey,
					originalSelector,
					originalThinkingLevel: parsedOriginal?.thinkingLevel,
				};
				// `fallbackCandidates` is the default-availability pool, which ignores
				// cross-provider env aliases (`xai-oauth` borrowing `XAI_API_KEY`).
				// An explicit chain entry is bound only by the `enabledModels` scope,
				// so outside one it resolves from its provider's catalog and
				// `hasModelAuth` decides whether requests can authenticate.
				const scopedByEnabledModels = (cfgEnabledModels.get(settings)?.length ?? 0) > 0;
				const disabledProviders = cfgDisabledProviders.get(settings);
				for (const candidate of findRetryFallbackCandidates(
					fallbackContext,
					chainKey,
					originalSelector,
					originalModel,
					{ allowMissingPrimary: true },
				)) {
					let resolved = parseModelPattern(candidate.raw, fallbackCandidates, modelMatchPreferences);
					if (!resolved.model && !scopedByEnabledModels && !disabledProviders?.includes(candidate.provider)) {
						resolved = parseModelPattern(
							candidate.raw,
							modelRegistry.getProviderModels(candidate.provider),
							modelMatchPreferences,
						);
					}
					if (!resolved.model || !hasModelAuth(resolved.model)) continue;
					model = resolved.model;
					initialRetryFallback = retryFallback;
					modelFallbackMessage = undefined;
					if (resolved.explicitThinkingLevel) {
						restoredSessionThinkingLevel = resolved.thinkingLevel;
					} else if (retryFallback.originalThinkingLevel !== undefined) {
						restoredSessionThinkingLevel = retryFallback.originalThinkingLevel;
					}
					adoptThinkingForModel(resolved.model);
					return true;
				}
				return false;
			};

			await tryResolveDefaultRole();

			if (!model) {
				let fallbackCandidates = await resolveAllowedModels(modelRegistry, settings, modelMatchPreferences);
				let pick = pickDefaultAvailableModel(fallbackCandidates.filter(hasModelAuth), provider =>
					modelRegistry.hasConcreteAuth(provider),
				);

				// Cold-cache discovery race (issues #6114, #6162): a discovery
				// provider (models.yml openai-models-list, LM Studio/Ollama/
				// llama.cpp, or an openai-compat proxy) ships no static models, so
				// the static+cached catalog resolved nothing above. Background
				// discovery in main.ts fires only AFTER createAgentSession returns,
				// so on a cache-cold boot the configured default stays unresolved.
				// Await one cache-aware discovery pass before choosing either its
				// configured retry fallback or an unrelated provider default.
				const defaultRoleConfigured = Boolean(settings.getModelRole("default"));
				if (
					!hasExplicitModel &&
					(defaultRoleConfigured || !pick) &&
					modelRegistry.getDiscoverableProviders().length > 0
				) {
					await logger.time("resolveModelDiscoveryFallback", () => modelRegistry.refresh("online-if-uncached"));
					if (!(await tryResolveDefaultRole()) && !model) {
						fallbackCandidates = await resolveAllowedModels(modelRegistry, settings, modelMatchPreferences);
						pick = pickDefaultAvailableModel(fallbackCandidates.filter(hasModelAuth), provider =>
							modelRegistry.hasConcreteAuth(provider),
						);
					}
				}

				if (!model && !tryResolveDefaultRoleFallback(fallbackCandidates) && pick) {
					model = pick;
					adoptThinkingForModel(pick);
					// A configured default that no longer resolves (a renamed or retired
					// id) must not be replaced silently; the suffix below names `pick`.
					// The checks above ran against usable models only, so tell a model
					// the catalog lacks apart from one without credentials or scope.
					const configuredDefault = settings.getModelRole("default");
					if (configuredDefault && !hasExplicitModel) {
						const inCatalog = resolveModelRoleValue(configuredDefault, modelRegistry.getAll(), {
							settings,
							matchPreferences: modelMatchPreferences,
						}).model;
						const defaultReason = inCatalog
							? `Default model ${configuredDefault} is unavailable (no credentials, or not in enabledModels)`
							: `Default model ${configuredDefault} not found`;
						// Keep an earlier diagnostic (a saved session model that could not be restored).
						modelFallbackMessage = modelFallbackMessage
							? `${modelFallbackMessage}. ${defaultReason}`
							: defaultReason;
					}
				}
			}
			if (model) {
				if (modelFallbackMessage) {
					modelFallbackMessage += `. Using ${model.provider}/${model.id}`;
				}
			} else {
				const patterns = cfgEnabledModels.get(settings);
				modelFallbackMessage =
					patterns && patterns.length > 0
						? `No model available matching enabledModels (${patterns.join(", ")}) with usable credentials. Configure auth for an allowed provider or adjust enabledModels.`
						: "No default model selected. Use /login, set an API key environment variable, or select a local model with /model or --model.";
			}
		}

		if (deferredPrewalk) {
			const { target, patterns } = deferredPrewalk;
			const discoveryInFlight = runtimeDiscoveryPromise;
			const selection = await resolvePrewalkTarget(
				patterns,
				target,
				modelRegistry,
				modelMatchPreferences,
				disabledProviderIds(settings),
				{ beforeRefresh: discoveryInFlight ? () => discoveryInFlight : undefined },
			);
			prewalk = selection.prewalk;
			deferredPrewalk = undefined;
			for (const warning of selection.warnings) {
				logger.warn("Prewalk startup warning", { warning });
				options.onPrewalkWarning?.(warning);
			}
		}

		if (model) {
			const selectedModel = model;
			const refreshedModel = await logger.time("refreshInitialModelMetadata", () =>
				modelRegistry.refreshSelectedModelMetadata(selectedModel),
			);
			if (refreshedModel !== selectedModel) {
				model = refreshedModel;
				adoptThinkingForModel(refreshedModel);
			}
		}

		// A first-turn user tail has no assistant metadata to copy. Once startup
		// has selected its final model, use that model to terminate the
		// interrupted turn before the live agent consumes the restored context.
		if (model) {
			const selectedModelAbort = createInterruptedTurnAbortMessage(existingBranch, {
				api: model.api,
				provider: model.provider,
				model: model.id,
			});
			if (selectedModelAbort) {
				for (const result of createInterruptedToolResults(existingBranch)) sessionManager.appendMessage(result);
				sessionManager.appendMessage(selectedModelAbort);
				existingBranch = logger.time("getRecoveredUserTailBranch", () => sessionManager.getBranch());
				existingSession = logger.time("loadRecoveredUserTailContext", () => sessionManager.buildSessionContext());
			}
		}

		// Discovery started with the other cwd/agentDir-only scans, before model
		// resolution and tool construction, so command module I/O stays off the
		// session-creation critical path.
		const extensionRunner: ExtensionRunner = new ExtensionRunner(
			extensionsResult.extensions,
			extensionsResult.runtime,
			cwd,
			sessionManager,
			modelRegistry,
			() => undefined,
			settings,
			localProtocolOptions,
			{
				getSnapshot: () => (hasSession ? session.getAsyncJobSnapshot() : null),
				cancel: id => hasSession && session.cancelAsyncJob(id),
			},
			Object.freeze({
				kind: isSubagentSession ? "sub" : "main",
				id: resolvedAgentId,
				name: resolvedAgentName,
				depth: taskDepth,
				...(options.parentAgentId ? { parentId: options.parentAgentId } : {}),
			}),
		);
		// A dialog waits for the user, not the agent: the session lets the display sleep while one is open.
		const trackUserWait: UserWaitTracker = dialog => (hasSession ? session.waitForUser(dialog) : dialog());
		extensionRunner.setUserWaitTracker(trackUserWait);

		credentialDisabledTarget = extensionRunner;
		for (const event of startupCredentialDisabledEvents.splice(0)) {
			// Discard return: any handler error is routed through runner.onError listeners.
			void extensionRunner.emitCredentialDisabled(event);
		}

		function prepareSecretArguments(
			obfuscator: SecretObfuscator | undefined,
			args: Record<string, unknown>,
			toolName: string,
		): Record<string, unknown> {
			if (
				!obfuscator?.obfuscates() ||
				NON_DEOBFUSCATED_TOOLS.has(toolName) ||
				(toolName === "write" && typeof args.path === "string" && args.path.startsWith("out://"))
			)
				return args;
			const prepared = deobfuscateToolArguments(obfuscator, args);
			if (prepared !== args && toolName === "bash" && typeof args.name === "string") {
				throw new Error(
					"Secret placeholders cannot be substituted in a persistent shell service. Use a foreground or session job.",
				);
			}
			return prepared;
		}

		const toolSecretBoundary = (): ToolSecretBoundary | undefined => {
			const obfuscator = secrets.obfuscator;
			if (!obfuscator?.obfuscates()) return undefined;
			return {
				prepareArguments: (args, toolName) => prepareSecretArguments(obfuscator, args, toolName),
				sanitizeArguments: args => obfuscateToolArguments(obfuscator, args),
				transformResult: result => obfuscator.withOutputRedaction(() => obfuscateToolResult(obfuscator, result)),
				sanitizeText: text => obfuscator.withOutputRedaction(() => obfuscator.obfuscate(text)),
			};
		};
		const getSessionContext = () => ({
			sessionManager,
			modelRegistry,
			model: agent.state.model,
			isIdle: () => !session.isStreaming,
			hasQueuedMessages: () => session.queuedMessageCount > 0,
			abort: () => {
				session.abort({ reason: USER_INTERRUPT_LABEL });
			},
			settings,
			localProtocolOptions,
			autoApprove: options.autoApprove ?? false,
			toolSecrets: toolSecretBoundary(),
			approvalBroker: extensionRunner.approvalBroker,
		});
		const toolContextStore = new ToolContextStore(getSessionContext, trackUserWait);
		toolSession.getToolContext = () => toolContextStore.getContext();
		const setSessionActiveToolNames = (names: Iterable<string>): void => {
			const snapshot = Array.from(names);
			setActiveToolNames(snapshot);
			toolContextStore.setToolNames(snapshot);
		};
		// Native built-in implementations backing same-tool `ctx.invokeTool`, so a tool that
		// re-registers a built-in (e.g. wrapping `write`) can delegate to the original — reaching the
		// unwrapped native execute, which inherits the caller's already-granted approval rather than
		// re-running the gate. Seeded from the toolCommands registry when present (it retains discoverable
		// built-ins like `browser` that toolCommands partitioning removes from the active tool array), else
		// from the built-in registry; captured before the ExtensionToolWrapper pass so the natives
		// stay unwrapped. The extension runner exposes it to re-registered tools via createContext.
		const nativeToolsByName = new Map<string, Tool>(toolSession.toolCommands?.tools ?? undefined);

		const registeredTools = admitsExtensionTools ? extensionRunner.getAllRegisteredTools() : [];
		const initialRegisteredTools = new WeakSet(registeredTools);
		// Manager-owned proxies register like SDK custom tools but are classified
		// as manager tools via their origins. An explicitly supplied custom tool
		// keeps its name: the proxy is dropped rather than registered as a loser
		// whose manager classification would let a refresh replace the winner.
		const explicitCustomTools =
			restrictToolNames && options.allowRestrictedCustomTools !== true
				? []
				: (options.customTools?.filter(tool => !isLegacyBuiltinToolDefinition(tool)) ?? []);
		const explicitCustomToolNames = new Set(explicitCustomTools.map(tool => tool.name));
		const sdkMcpTools = restrictToolNames
			? []
			: (options.mcpTools ?? []).filter(tool => !explicitCustomToolNames.has(tool.name));
		initialMcpManagerTools.push(...sdkMcpTools);
		const sdkCustomTools = [...sdkMcpTools, ...explicitCustomTools];
		const catalog = options.hostedSubagents?.toolCatalog?.(sdkCustomTools);
		if (catalog) sdkCustomTools.push(catalog.search);
		const sdkCustomToolNames = new Set(sdkCustomTools.map(tool => tool.name));
		const allCustomTools = [
			...registeredTools,
			...sdkCustomTools.map(tool => {
				const definition = isCustomTool(tool) ? customToolToDefinition(tool) : tool;
				return { definition, extensionPath: "<sdk>", sourceInfo: extensionToolSourceInfo(definition, "<sdk>") };
			}),
		];
		// `wrapToolWithMetaNotice` runs the centralized large-output → artifact spill.
		// Built-in tools get it in `createTools`; extension, SDK-custom, image-gen,
		// TTS, and startup (non-deferred) MCP tools all funnel through here, so apply
		// it once at this adapter boundary (idempotent — a no-op if already wrapped).
		const wrappedExtensionTools: Tool[] = deduplicateMCPToolsByName(
			wrapRegisteredTools(allCustomTools, extensionRunner).map(wrapToolWithMetaNotice),
		);
		const initialMcpManagerToolNames = new Set<string>();
		for (const tool of wrappedExtensionTools) {
			const originKey = getMCPToolOriginKey(tool);
			const matchesManagerOrigin =
				originKey !== undefined &&
				initialMcpManagerTools.some(
					managerTool => managerTool.name === tool.name && getMCPToolOriginKey(managerTool) === originKey,
				);
			if (matchesManagerOrigin) initialMcpManagerToolNames.add(tool.name);
		}

		// All built-in tools are active (conditional tools like git/ask return null from factory if disabled)
		const builtInRegistryToolNames = toolSession.toolCommands?.builtInNames ?? new Set(toolRegistry.keys());
		// Capture the native built-in implementations before extension re-registration replaces registry
		// entries and before the ExtensionToolWrapper pass below, so `ctx.invokeTool` reaches the
		// unwrapped native execute (inheriting the caller's already-granted approval, not re-gating).
		for (const [name, tool] of toolRegistry) {
			nativeToolsByName.set(name, tool);
		}
		for (const tool of wrappedExtensionTools) {
			toolRegistry.set(tool.name, tool);
			builtInRegistryToolNames.delete(tool.name);
		}
		// Expose the native built-ins to same-tool `ctx.invokeTool` on re-registered tools. Set after
		// the override loop so the map holds the natives, not the extension replacements. The context
		// factory is the loop's own tool context, so a delegated native call sees ordinary session state.
		extensionRunner.setNativeToolResolver(name => {
			const tool = nativeToolsByName.get(name);
			return tool ? { tool, makeContext: () => toolContextStore.getContext() } : undefined;
		});
		if (deferMCPDiscoveryForUI && mcpManager) {
			for (const name of collectPendingMCPToolNames(options.toolNames)) {
				if (!toolRegistry.has(name)) {
					toolRegistry.set(name, createPendingMCPTool(name));
					initialMcpManagerToolNames.add(name);
				}
			}
		}

		// Wrap every tool with `ExtensionToolWrapper` so the per-tool approval gate runs on every
		// call site, regardless of whether any user extensions are loaded. See the runner-construction
		// comment above for the safety invariant this enforces.
		for (const tool of toolRegistry.values()) {
			toolRegistry.set(tool.name, new ExtensionToolWrapper(tool, extensionRunner));
		}
		const settingsGatedCustomEntries = new Map<string, Tool>();
		const reconcileSettingsGatedCustomTools = async (): Promise<{ added: Tool[]; removed: string[] }> => {
			return { added: [], removed: [] };
		};
		const ensureGoalRegistered = (): Promise<boolean> => Promise.resolve(false);

		// `tools.commands` flips allocate or release the tool command state createTools
		// builds over the canonical map; the session re-partitions on its next apply. Mounting
		// needs a native `bash` to run the commands, in the registry slot or behind a same-name
		// extension override.
		const commandHostAvailable = (): boolean =>
			toolCommandHostAvailable(builtInRegistryToolNames, name => extensionRunner.hasNativeTool(name));
		const syncToolCommandState = (): void => {
			const wanted =
				!restrictToolNames && cfgToolsCommands.get(settings) && toolRegistry.has("bash") && commandHostAvailable();
			if (wanted === (toolSession.toolCommands !== undefined)) return;
			if (wanted) {
				toolSession.toolCommands = createToolCommandState(toolSession, toolRegistry, builtInRegistryToolNames);
				return;
			}
			toolSession.toolCommands?.mountedNames.clear();
			toolSession.toolCommands = undefined;
		};
		// Settings-gated tools follow live settings: `AgentSession.reconcileBuiltinTools`
		// (run on every gating setting change) calls this under the registry lock.
		// Built-ins re-run the shared `createTools` plan, so explicit lists, restricted
		// sessions and task depth are honored exactly as at construction; a same-named
		// extension tool keeps its registry slot and only its native backing changes.
		const reconcileSettingsGatedTools = async (
			isBuiltIn: (name: string) => boolean,
		): Promise<SettingsGatedToolDelta> => {
			const plan = await resolveBuiltinToolPlan(toolSession, options.toolNames);
			const planned = new Set(plan.names);
			const explicitToolNames = options.toolNames ? new Set(normalizeToolNames(options.toolNames)) : undefined;
			const added: { name: string; builtIn: boolean; activate: boolean }[] = [];
			const removed: string[] = [];
			for (const name of SETTINGS_GATED_BUILTIN_TOOL_NAMES) {
				const registered = toolRegistry.has(name);
				if (!plan.isAllowed(name)) {
					nativeToolsByName.delete(name);
					if (!registered || !isBuiltIn(name)) continue;
					toolRegistry.delete(name);
					builtInRegistryToolNames.delete(name);
					removed.push(name);
					continue;
				}
				if (!planned.has(name) || (registered && (isBuiltIn(name) || nativeToolsByName.has(name)))) continue;
				const tool = await logger.time(`createTools:${name}:settings`, BUILTIN_TOOLS[name], toolSession);
				if (!tool) continue;
				const native = wrapToolWithMetaNotice(tool);
				nativeToolsByName.set(name, native);
				if (registered) continue;
				toolRegistry.set(name, new ExtensionToolWrapper(native, extensionRunner) as Tool);
				builtInRegistryToolNames.add(name);
				// As at construction: explicit lists activate requested names, session-managed
				// force-includes and the checkpoint/rewind pair; other auto-includes stay inactive.
				const activate = explicitToolNames
					? explicitToolNames.has(name) || SESSION_MANAGED_BUILTIN_TOOL_NAMES.includes(name)
					: native.hidden !== true;
				added.push({ name, builtIn: true, activate });
			}
			const custom = await reconcileSettingsGatedCustomTools();
			removed.push(...custom.removed);
			for (const entry of custom.added) {
				added.push({ name: entry.name, builtIn: false, activate: entry.hidden !== true });
			}
			syncToolCommandState();
			return { added, removed, toolCommands: toolSession.toolCommands };
		};

		// oxlint-disable-next-line prefer-const -- captured by tool command closures before assignment
		let cursorEventEmitter: ((event: AgentEvent) => void) | undefined;
		// Cursor and the agent loop may call a mounted tool command by its tool
		// name. Resolve that name from the canonical map and apply the same
		// execution-only ACP decorator the command handler uses; docs and
		// renderer lookup continue to use the undecorated canonical instance.
		//
		// `advertised` is the agent loop's per-request tool snapshot, the very set
		// exact-name dispatch just searched. It is NOT read from `agent.state`:
		// an MCP `tools/list_changed` reassigns the agent's tools mid-stream, so
		// live state can hold a roster the model never saw for this request, and
		// recovering a name against it would dispatch a tool that was never
		// advertised while exact dispatch still answered from the snapshot.
		// Callers with no request snapshot (the Cursor exec bridge) pass none and
		// get tool command resolution only.
		const resolveToolCommandTool = (name: string, advertised: readonly AgentTool[] = []): AgentTool | undefined => {
			const state = toolSession.toolCommands;
			// An exact mounted name is the name itself, not a guess.
			const exact = state ? resolveMountedToolCommandExecutable(state, name) : undefined;
			if (exact) return exact;
			// One lookup spanning BOTH presentation sets this request can reach, so
			// the uniqueness rule applies across their union: an alias answered by
			// a mounted command AND by a different advertised tool is ambiguous, not
			// a race the mounted set happens to win.
			//
			// Tool command state exists only when `tools.commands` is on and the
			// session is unrestricted (`createTools`), so the advertised arm is what
			// recovers an MCP alias when there is no state at all. That arm reads a
			// set already execution-wrapped by `#applyActiveToolsByName`, so a
			// deselected, `defaultInactive`, or hidden tool stays unreachable and
			// no permission wrapper is bypassed. Only `mcp__`
			// names yield candidates, so no first-party tool is reachable this way.
			return resolveMCPToolAlias(
				name,
				candidate =>
					(state ? resolveMountedToolCommandExecutable(state, candidate) : undefined) ??
					advertised.find(tool => tool.name === candidate),
			);
		};
		const suggestToolCommandNames = (): Iterable<string> => toolSession.toolCommands?.mountedNames ?? [];

		const resolveInlineToolDescriptors = (): boolean =>
			shouldInlineToolDescriptors(cfgInlineToolDescriptors.get(settings), (agent?.state.model ?? model)?.id);
		// Instructions from MCP servers the host connects outside `mcpManager`
		// (ACP client-declared servers); installed via
		// `AgentSession.setMcpServerInstructionsSource`.
		let hostMcpServerInstructions: (() => Map<string, string> | undefined) | undefined;
		/** Live server instructions from the session's own manager and any host source, sorted by server name. */
		const readMcpServerInstructions = (): Map<string, string> | undefined => {
			const own = mcpManager?.getServerInstructions();
			const hosted = hostMcpServerInstructions?.();
			if (!hosted || hosted.size === 0) return own;
			if (!own || own.size === 0) return hosted;
			return new Map([...own, ...hosted].sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0)));
		};
		const rebuildSystemPrompt: SystemPromptRebuilder = async (
			toolNames,
			tools,
			toolCommands,
		): Promise<BuildSystemPromptResult> => {
			const promptCwd = sessionManager.getCwd();
			let activeRepoContext = initialActiveRepoContext;
			// Re-discover rules and context files from disk on every session-scoped
			// rebuild. The rule buckets are otherwise frozen at
			// session creation, so a `RULES.md` (or any rule) created or edited while omp
			// runs never reaches the prompt on /clear or /new until restart (issue #10940).
			// resetCapabilities() clears the fs cache at those boundaries, so this observes
			// the current file. TTSR registrations are replaced from the new snapshot while
			// injection state is retained only for rule names that remain registered.
			// Sessions handed an explicit rule set (subagents inherit the parent's) keep it
			// but still re-bucket, so live `ttsr.*` filter changes apply to them too.
			if (hasSession) {
				const disabledExtensions = [...cfgDisabledExtensions.get(settings)];
				// These reads share only the cwd and discovery scope. Start them together:
				// a slow repository lookup must not delay context files or rules, including
				// the first refresh after session_start hooks have edited those files.
				const [repoContext, refreshedContextFiles, ruleItems] = await Promise.all([
					logger.time("resolveActiveRepoContext", resolveRepoContext, promptCwd),
					pinnedContextFiles === undefined
						? logger.time("discoverContextFiles", discoverContextFiles, promptCwd, agentDir, disabledExtensions)
						: undefined,
					options.rules ??
						logger
							.time("rediscoverRules", () =>
								// Rebuilds run outside the creation-time invocation scope; pass the
								// session's effective roots so overlay/runtime `extensions:` survive.
								loadCapability<Rule>(ruleCapability.id, {
									cwd: promptCwd,
									agentDir,
									disabledExtensions,
									extensionRoots: buildSessionExtensionRoots(),
								}),
							)
							.then(result => result.items),
				]);
				activeRepoContext = repoContext;
				if (refreshedContextFiles !== undefined) {
					contextFiles = contextFileFilter(refreshedContextFiles);
					toolSession.contextFiles = contextFiles;
				}
				const buckets = bucketRules(ruleItems, undefined, {
					agentName: resolvedAgentName,
				});
				rulebookRules = buckets.rulebookRules;
				alwaysApplyRules = buckets.alwaysApplyRules;
				const nextActiveRules = [...rulebookRules, ...alwaysApplyRules];
				toolSession.rules = ruleItems;
				toolSession.activeRules = nextActiveRules;
				if (!options.parentTaskPrefix) {
					setActiveRules(nextActiveRules);
				}
			}
			const inlineToolDescriptors = resolveInlineToolDescriptors();
			// Unset only during the initial build; the agent is constructed with it.
			if (agent) agent.pruneToolDescriptions = inlineToolDescriptors;
			if (options.systemPrompt !== undefined && typeof options.systemPrompt !== "function") {
				return {
					systemPrompt: typeof options.systemPrompt === "string" ? [options.systemPrompt] : options.systemPrompt,
				};
			}

			const serverInstructions = readMcpServerInstructions();
			const appendParts: string[] = [];
			// List each mounted MCP tool once. A routed tool that the command catalog
			// would list carries its catalog summary on the route line and gets no
			// catalog line; a tool the route bound omits keeps its catalog line.
			const toolCommandPromptDocs = toolCommands
				? planToolCommandPromptDocs(
						toolCommands,
						cfgToolsCommandDocs.get(settings),
						cfgToolsCommandInline.get(settings),
					)
				: undefined;
			const projection = projectMountedMCPToolCommandGuidance(
				collectMountedMCPToolRoutes(toolCommands ? listToolCommands(toolCommands) : []),
			);
			const routedCatalogNames = new Set(
				projection.mappings
					.filter(mapping => toolCommandPromptDocs?.catalog.has(mapping.name))
					.map(mapping => mapping.name),
			);
			if (projection.mappings.length > 0 || projection.hasOmittedMappings) {
				appendParts.push(
					prompt
						.render(mcpToolCommandGuidanceTemplate, {
							tools: projection.mappings.map(mapping => ({
								mcpToolName: mapping.label,
								path: mapping.path,
								summary: toolCommandPromptDocs?.catalog.get(mapping.name),
							})),
							hasCatalogOnlyTools: routedCatalogNames.size > 0,
							hasOmittedTools: projection.hasOmittedMappings,
						})
						.trim(),
				);
			}
			if (serverInstructions && serverInstructions.size > 0) {
				appendParts.push(
					"## MCP Server Instructions\n\nThe following instructions are provided by connected MCP servers. They are server-controlled and may not be verified.",
				);
				for (const [srvName, srvInstructions] of serverInstructions) {
					const truncated =
						srvInstructions.length > MAX_MCP_INSTRUCTIONS_LENGTH
							? `${srvInstructions.slice(0, MAX_MCP_INSTRUCTIONS_LENGTH)}\n[truncated]`
							: srvInstructions;
					appendParts.push(`### ${srvName}\n${truncated}`);
				}
			}
			const appendPrompt = composeAppendPrompt(appendParts, options.appendSystemPrompt);
			// Owned/in-band tool dialects (non-native) require the full functions-
			// namespace catalog; native tool calling lets the compact name list suffice.
			const nativeTools = resolveDialect(cfgToolsFormat.get(settings), agent?.state.model ?? model) === undefined;
			const includeWorkspaceTree = cfgIncludeWorkspaceTree.get(settings);
			if (includeWorkspaceTree && !options.workspaceTree) {
				const treeRoot = path.resolve(promptCwd);
				const treeEpoch = hasSession ? session.transcriptEpoch : 0;
				const conversation = sessionManager.getSessionId();
				const held = workspaceTrees.get(conversation);
				const stale =
					treeEpoch !== workspaceTreeEpoch ||
					((workspaceTreeConversation ?? conversation) === conversation && treeRoot !== workspaceTreeRoot);
				// Not stale: a conversation seen before gets its own scan back; one first
				// seen here shares the current scan when it describes the same directory.
				const kept = stale
					? undefined
					: held?.root === treeRoot
						? held.scan
						: treeRoot === workspaceTreeRoot
							? workspaceTreePromise
							: undefined;
				const scan = kept ?? scanWorkspaceTree(treeRoot);
				workspaceTrees.set(conversation, { root: treeRoot, scan });
				workspaceTreeConversation = conversation;
				workspaceTreeRoot = treeRoot;
				workspaceTreeEpoch = treeEpoch;
				if (scan !== workspaceTreePromise) {
					workspaceTreePromise = scan;
					scan.then(
						tree => {
							if (workspaceTreePromise === scan) lateWorkspaceTree = tree;
						},
						() => {},
					);
				}
			}
			// Mounted reader commands stay out of the direct inventory, but their skill
			// capability still drives catalog/URI guidance: project them into the
			// compact metadata map (inventory rendering stays driven by `toolNames`).
			const mountedPromptToolNames = toolCommands ? toolCommandEntries(toolCommands).map(entry => entry.name) : [];
			const promptTools = projectSystemPromptToolMetadata(
				tools,
				nativeTools && !inlineToolDescriptors
					? { mode: "compact", toolNames: [...toolNames, ...mountedPromptToolNames] }
					: { mode: "full" },
			);
			const defaultPrompt = await buildSystemPromptInternal({
				cwd: promptCwd,
				additionalWorkspaceRoots: sessionManager.getAdditionalDirectories(),
				noContextFiles: options.noContextFiles,
				excludeAgentsMd,
				mountedCommands: toolCommands ? toolCommandEntries(toolCommands) : [],
				toolCommandDocs: toolCommandPromptDocs
					? renderToolCommandPromptDocs(toolCommandPromptDocs, routedCatalogNames)
					: "",
				resolvedCustomPrompt: options.customSystemPrompt,
				systemPromptTemplate: options.systemPromptTemplate,
				modelSystemPromptTemplates: systemPromptTemplatePatterns.get(settings),
				skills: cfgSkillful.get(settings) ? (session?.promptSkills ?? skills) : [],
				hiddenSkills: session?.hiddenSkillNames,
				contextFiles,
				tools: promptTools,
				toolNames,
				rules: rulebookRules,
				alwaysApplyRules,
				resolvedAppendSystemPrompt: appendPrompt,
				skillsSettings: cfgSkills.get(settings),
				inlineToolDescriptors,
				nativeTools,
				intentField: intentTracingActive(settings) ? INTENT_FIELD : undefined,
				eagerTasks: agentKind === "main" && cfgTaskEager.get(settings) !== "default",
				eagerTasksAlways: agentKind === "main" && cfgTaskEager.get(settings) === "always",
				taskBatch: cfgTaskBatch.get(settings),
				scoutAvailable: isScoutSpawnable(cfgTaskDisabledAgents.get(settings), options.spawns ?? "*"),
				delegationBias: sessionDelegationBias(toolSession),
				taskIrcEnabled: !restrictToolNames && isIrcEnabled(settings, options.taskDepth ?? 0, isSubagentSession),
				autoQaEnabled: false,
				ovnfs: ovnfsCommand(settings),
				secretsEnabled: isSecretsPasteEnabled(cfgSecretsEnabled.get(settings)),
				workspaceTree: workspaceTreePromise ?? emptyWorkspaceTree,
				includeWorkspaceTree,
				securityEnabled: cfgSecurityEnabled.get(settings),
				settingsApproval: toolSession.settingsApproval === true,
				outReplies: outRepliesActive(settings, tuiTranscript),
				crossInstanceAgents: cfgTaskCrossInstance.get(settings),
				evalPreludes: undefined,
				model: getActiveModelString(),
				includeModelInPrompt: cfgIncludeModelInPrompt.get(settings),
				personality: agentKind === "sub" ? "none" : cfgPersonality.get(settings),
				subagent: agentKind === "sub",
				agentMessaging: isIrcEnabled(settings, options.taskDepth ?? 0, isSubagentSession),
				encourageEdits: cfgEncourageEdits.get(settings),
				activeRepoContext,
			});

			if (typeof options.systemPrompt !== "function") {
				return defaultPrompt;
			}
			const customPrompt = options.systemPrompt(defaultPrompt.systemPrompt);
			return {
				systemPrompt: typeof customPrompt === "string" ? [customPrompt] : customPrompt,
				// The viewer attributes only default blocks the callback left unchanged.
				sources: defaultPrompt.sources,
			};
		};

		const toolNamesFromRegistry = Array.from(toolRegistry.keys());
		const explicitlyRequestedToolNames = options.toolNames ? normalizeToolNames(options.toolNames) : undefined;
		// When `requireYieldTool` is set, the subagent's prompts and idle-reminders demand a
		// `yield` call to terminate. The tool registry already includes `yield` (see
		// `createTools`), but an explicit `toolNames` list (agent frontmatter `tools` omits
		// it) would otherwise drop it from the active set — leaving the model unable to
		// satisfy the contract.
		if (
			options.requireYieldTool === true &&
			explicitlyRequestedToolNames &&
			!explicitlyRequestedToolNames.includes("yield")
		) {
			explicitlyRequestedToolNames.push("yield");
		}
		// Session-managed builtins may be force-included by createTools. Keep the
		// active set consistent with that registry decision, using built-in
		// provenance so same-named extension tools are never force-activated.
		if (!restrictToolNames && explicitlyRequestedToolNames) {
			for (const name of SESSION_MANAGED_BUILTIN_TOOL_NAMES) {
				if (builtInToolNames.includes(name) && !explicitlyRequestedToolNames.includes(name)) {
					explicitlyRequestedToolNames.push(name);
				}
			}
		}
		// Checkpoint and rewind are a pair: `createTools` auto-includes the sister
		// tool in the registry, but an explicit `toolNames` list would otherwise
		// drop it from the ACTIVE set — leaving the agent able to checkpoint but
		// unable to rewind (or vice versa). Mirror the pairing here. Unlike the
		// manage_skill/learn mirror above, this is a safety pairing — it applies
		// to restricted sessions too.
		if (explicitlyRequestedToolNames) {
			if (builtInToolNames.includes("checkpoint") && !explicitlyRequestedToolNames.includes("rewind")) {
				explicitlyRequestedToolNames.push("rewind");
			} else if (builtInToolNames.includes("rewind") && !explicitlyRequestedToolNames.includes("checkpoint")) {
				explicitlyRequestedToolNames.push("checkpoint");
			}
		}
		const requestedToolNames = explicitlyRequestedToolNames ?? toolNamesFromRegistry;
		const normalizedRequested = requestedToolNames.filter(name => toolRegistry.has(name));
		const defaultInactiveToolNames = new Set(
			toolNamesFromRegistry.filter(name => {
				const tool = toolRegistry.get(name);
				return tool?.defaultInactive === true || tool?.hidden === true;
			}),
		);
		const requestedActiveToolNames = normalizedRequested.filter(name => name !== "goal");
		const explicitlyRequestedToolNameSet = explicitlyRequestedToolNames
			? new Set(explicitlyRequestedToolNames)
			: undefined;
		const inheritedMountedNames = options.mountedToolNames && new Set(options.mountedToolNames);
		const presentationPinnedToolNames =
			explicitlyRequestedToolNames && inheritedMountedNames
				? new Set(explicitlyRequestedToolNames.filter(name => !inheritedMountedNames.has(name)))
				: explicitlyRequestedToolNameSet;
		// Special tools are never requested: their presentation follows the command
		// transport and whether each has something to act on (see below).
		const initialRequestedActiveToolNames = (
			options.toolNames
				? requestedActiveToolNames
				: requestedActiveToolNames.filter(name => !defaultInactiveToolNames.has(name))
		).filter(name => !SPECIAL_TOOL_NAMES.has(name));
		let initialToolNames = [...initialRequestedActiveToolNames];

		// Custom tools and extension-registered tools are always included
		// unless the effective registry winner is hidden / defaultInactive. Restricted callers own the list.
		const alwaysInclude: string[] = restrictToolNames
			? []
			: [
					...sdkCustomTools.map(t => t.name),
					...registeredTools.map(t => t.definition.name),
					...settingsGatedCustomEntries.keys(),
				].filter(name => !defaultInactiveToolNames.has(name));
		for (const name of alwaysInclude) {
			if (toolRegistry.has(name) && !initialToolNames.includes(name)) {
				initialToolNames.push(name);
			}
		}
		initialToolNames = presentationOrder(initialToolNames, builtInRegistryToolNames);

		// Pre-register in the global agent registry BEFORE building the system prompt,
		// so that subagents launched in the same parallel batch can see each other in
		// their initial `# IRC Peers` block (rendered inside `rebuildSystemPrompt`).
		// The session reference is attached after construction below.
		const registrationInput = {
			id: resolvedAgentId,
			displayName: resolvedAgentDisplayName,
			kind: agentKind,
			parentId: options.parentAgentId,
			parentSessionKey: options.parentSessionKey,
			history: options.rootSessionId === undefined ? undefined : { rootSessionId: options.rootSessionId },
			session: null,
			sessionFile: sessionManager.getSessionFile() ?? null,
			status: "running" as const,
		};
		registeredAgentRef =
			options.expectedAgentRef === undefined
				? agentRegistry.register(registrationInput)
				: agentRegistry.registerIfAvailable(registrationInput, options.expectedAgentRef);
		if (!registeredAgentRef && options.expectedAgentRef === null) {
			// A fresh spawn collided with an id registered since the check at the
			// start. If a provably-dead parked corpse holds it, reclaim it so this new
			// generation can take the id instead of failing forever at construction
			// (#8490).
			if (await freeAgentIdForSpawn(agentRegistry, resolvedAgentId)) {
				registeredAgentRef = agentRegistry.registerIfAvailable(registrationInput, null);
			}
		}
		if (!registeredAgentRef) {
			throw new AgentIdOwnedError(resolvedAgentId);
		}
		// A reused parked ref remains parked until the new AgentSession is fully
		// constructed and attached. Startup failure therefore leaves it revivable.
		hasRegistered = options.expectedAgentRef === undefined || options.expectedAgentRef === null;

		// Partition the initial enabled set for the command transport. Tool instances
		// remain in the canonical map; only presentation names move between layers.
		// Tools run as commands inside the `bash` tool, so mounting engages only
		// when `bash` starts enabled and a tool that can run them is still there.
		const commandTransportActive =
			toolSession.toolCommands !== undefined && commandHostAvailable() && initialToolNames.includes("bash");
		if (toolSession.toolCommands) {
			const topLevelToolNames: string[] = [];
			const mountedNames: string[] = [];
			for (const name of initialToolNames) {
				const tool = toolRegistry.get(name);
				const explicitlyRequested = presentationPinnedToolNames?.has(name) === true;
				if (tool && commandTransportActive && !explicitlyRequested && isMountableAsToolCommand(tool))
					mountedNames.push(name);
				else topLevelToolNames.push(name);
			}
			toolSession.toolCommands.mountedNames.clear();
			for (const name of mountedNames) toolSession.toolCommands.mountedNames.add(name);
			initialToolNames = topLevelToolNames;
		}
		// Without the command transport, the special tools present top-level.
		if (!commandTransportActive) {
			const topLevelTools = initialToolNames.flatMap(name => {
				const tool = toolRegistry.get(name);
				return tool ? [tool] : [];
			});
			const planModeEnabled = toolSession.getPlanModeState?.()?.enabled === true;
			for (const name of SPECIAL_TOOL_NAMES) {
				if (toolRegistry.has(name) && specialToolApplies(name, { tools: topLevelTools, planModeEnabled })) {
					initialToolNames.push(name);
				}
			}
		}

		setSessionActiveToolNames(initialToolNames);
		const { systemPrompt, sources: systemPromptSources } = await logger.time(
			"buildSystemPrompt",
			rebuildSystemPrompt,
			initialToolNames,
			toolRegistry,
			toolSession.toolCommands,
		);

		const promptTemplates = await promptTemplatesPromise;
		toolSession.promptTemplates = promptTemplates;

		const slashCommands = await slashCommandsPromise;

		// Keep image blocks off the wire when they'd be rejected: either the user
		// disabled images (`images.blockImages`) or the active model's wire sends
		// none. The latter covers switching from a vision model to a text-only
		// one mid-session — historical image blocks would otherwise be replayed to
		// a provider that 400s on them (#5400) — and routes that strip images,
		// whose blocks would otherwise be normalized and published for nothing.
		// Read both dynamically so a `/model` switch or setting change takes
		// effect on the next turn.
		const convertToLlmWithBlockImages = (messages: AgentMessage[], reader: Model | undefined): Message[] => {
			const converted = convertToLlm(messages, reader, secrets.obfuscator);
			if (cfgImagesBlockImages.get(settings)) {
				return replaceLlmImagesWithText(converted, "Image reading is disabled.");
			}
			const activeModel = agent?.state.model ?? model;
			// Leave images in place when `images.describeForTextModels` will replace them in
			// `transformProviderContext`. Stripping first leaves only the omitted placeholder,
			// so this turn (and later ones) never see the vision description.
			if (
				activeModel &&
				!sendsImageInputOnWire(activeModel) &&
				!shouldDescribeImagesForTextModel(activeModel, settings)
			) {
				return replaceLlmImagesWithText(
					converted,
					"[image omitted: the active model does not support image input]",
				);
			}
			return converted;
		};

		// Final convertToLlm: live provider replay drops API-level refusal errors,
		// then applies secret obfuscation to the remaining outbound context.
		const convertToLlmFinal = (messages: AgentMessage[], reader: Model | undefined): Message[] => {
			const converted = filterProviderReplayMessages(convertToLlmWithBlockImages(messages, reader));
			const obfuscator = secrets.obfuscator;
			if (!obfuscator?.hasSecrets()) return converted;
			return obfuscateMessages(obfuscator, converted);
		};

		const transformContext = async (messages: AgentMessage[], signal?: AbortSignal) => {
			// Descriptions recorded by older versions were made for the model active back then; the provider
			// transform describes each image for the model actually receiving it.
			const current = messages.some(isLegacyImageDescription)
				? messages.filter(message => !isLegacyImageDescription(message))
				: messages;
			const withContext = await extensionRunner.emitContext(current, signal);
			return wrapSteeringForModel(withContext);
		};
		// Per-request provider-context transforms. Obfuscate FIRST so secrets are
		// redacted from text before snapcompact rasterizes it into PNG frames. Clamp
		// to the provider budget before normalizing decoder-incompatible images so
		// dropped historical images never pay a transcode cost.
		// URL-mirrored images: providers that fetch image URLs get a broker URL
		// instead of inline base64. Decoration runs LAST among image transforms so
		// the served bytes are exactly the bytes that would have shipped inline.
		// Shared by every conversation, so an image is described once for the session.
		const imageDescriptions = new ImageDescriptions(() => ({
			modelRegistry,
			settings,
			localProtocolOptions,
			telemetryConfig: agent?.telemetry,
			sessionId: sessionManager.getSessionId(),
			costGate: currentCostGate(),
			usageLedger: sessionManager,
		}));
		// One transform per conversation: the date/cwd reminder remembers what each
		// conversation was sent, so the main loop and every advisor get their own.
		// Only the main loop journals its reminders in the session.
		const createTransformProviderContext = (journal?: DateCwdReminderJournal) => {
			const dateCwdReminder = new DateCwdReminderInjector(journal);
			return async (context: Context, transformModel: Model, _signal?: AbortSignal): Promise<Context> => {
				if (catalog && context.tools) context = { ...context, tools: catalog.toolsForRequest(context.tools) };
				// First, so the obfuscator also redacts secrets a description read off an image.
				let transformed = await imageDescriptions.transform(context, transformModel, _signal);
				transformed = obfuscateProviderContext(secrets.obfuscator, transformed);
				transformed = clampProviderContextImages(transformed, transformModel);
				transformed = await normalizeProviderContextImagesForModel(
					transformed,
					transformModel,
					!cfgImagesNoAutoResize.get(settings),
				);
				transformed = await dropUnreadableContextImages(transformed, transformModel);
				transformed = clampProviderContextImageBytes(transformed, transformModel);
				if (options.noDateCwdReminder) return transformed;
				return dateCwdReminder.transform(
					transformed,
					formatLocalCalendarDate(),
					normalizePromptPath(sessionManager.getCwd()),
				);
			};
		};
		const transformProviderContext = createTransformProviderContext(
			createSessionDateCwdReminderJournal(sessionManager),
		);
		const onPayload = async (payload: unknown, model?: Model, signal?: AbortSignal) => {
			return await extensionRunner.emitBeforeProviderRequest(payload, model, signal);
		};
		const onResponse: SimpleStreamOptions["onResponse"] = async (response, model, signal) => {
			await extensionRunner.emitAfterProviderResponse(response, model, signal);
		};

		const setToolUIContext = (uiContext: ExtensionUIContext, hasUI: boolean) => {
			toolContextStore.setUIContext(uiContext, hasUI);
		};

		const initialTools = initialToolNames
			.map(name => toolRegistry.get(name))
			.filter((tool): tool is AgentTool => tool !== undefined);

		// `model` is final here: deferred patterns, auth fallback, and extension
		// role reclaim have all run, so a resolver can scope tiers to its family.
		const resolvedServiceTierByFamily = options.resolveServiceTierByFamily?.(model);
		const configuredServiceTierByFamily =
			resolvedServiceTierByFamily ??
			(hasServiceTierEntry ? (existingSession.serviceTier ?? {}) : cfgTiers.get(settings));
		const persistInitialServiceTier =
			options.openAIServiceTier !== undefined ||
			resolvedServiceTierByFamily !== undefined ||
			options.modelSpeed !== undefined;
		const initialServiceTierByFamily = { ...configuredServiceTierByFamily };
		if (options.openAIServiceTier === null) {
			delete initialServiceTierByFamily.openai;
		} else if (options.openAIServiceTier !== undefined) {
			initialServiceTierByFamily.openai = options.openAIServiceTier;
		}
		if (options.modelSpeed && model) {
			const family = serviceTierFamily(model);
			const setting = MODEL_SPEED_TIERS[options.modelSpeed];
			if (family && realizesServiceTierSetting(setting, model)) {
				const tier = serviceTierSettingToTier(setting);
				if (tier) initialServiceTierByFamily[family] = tier;
				else delete initialServiceTierByFamily[family];
			} else {
				logger.warn("Startup model cannot run the requested speed; keeping its configured tier", {
					model: formatModelString(model),
					speed: options.modelSpeed,
				});
			}
		}

		// One-shot launch-latency marker: fired the first time the loop dispatches
		// a chat request to the provider transport. See onFirstChatDispatch.
		let notifyFirstChatDispatch = options.onFirstChatDispatch;
		// Shared, settings-aware stream wrapper used by the main agent, advisor,
		// and side-channel requests (`/btw`, `/omfg`, IRC auto-replies, handoff).
		// Keeps OpenRouter sticky-routing variants, in-flight caps,
		// , and the loop guard consistent across every provider call
		// the session drives. Wrapped in a per-provider concurrency limiter so
		// each LLM HTTP request — not the whole subagent lifecycle — holds the
		// slot, preventing the nested-spawn deadlock from issue #3749.
		// Every attempt this session sends (primary, side-channel, advisor, cache warming,
		// image-source retries) passes the session tree's cost gate once it holds its
		// concurrency slot, and adds its cost to the gate before releasing the slot.
		const settingsBoundStreamFn = wrapStreamFnWithProviderConcurrency(
			settings,
			guardStreamFn(
				createSettingsAwareStreamFn(settings, undefined, {
					canAutoAccept: streamModel =>
						anthropicSlowModeHasNoSiblingHeadroom(modelRegistry.authStorage, streamModel, session?.sessionId),
					notify: (level, message) => session?.emitNotice(level, message, "anthropic-slow-mode"),
					onLane: lane => session?.noteAnthropicSlowModeLane(lane),
					disableServerSideFallback: options.disableServerSideFallback,
				}),
				currentCostGate,
			),
		);
		// Outbound credential-pattern redaction follows THIS session's `secrets.enabled` per
		// request, not the process-wide switch (the newest effect holder's): concurrent ACP/SDK
		// sessions in one process each keep their own policy.
		const secretWireNumbers = new SecretWireNumbers();
		const settingsAwareStreamFn: StreamFn = (streamModel, context, streamOptions) => {
			if (cfgOffline.get(settings) && streamModel.provider !== session?.model?.provider) {
				return Promise.reject(new Error("Offline mode restricts model calls to the active session provider."));
			}
			const obfuscator = secrets.obfuscator?.obfuscates() ? secrets.obfuscator : undefined;
			const secretWire =
				obfuscator && !streamModel.requiresGlyphTokenization
					? new SecretWireRequest(obfuscator, secretWireNumbers, context)
					: undefined;
			// Custom APIs take Context directly. Provider hooks and pi-native routing
			// win before that registry lookup; those paths require payload proof.
			const directContext =
				secretWire !== undefined &&
				streamModel.transport !== "pi-native" &&
				!getProviderHooks(streamModel.provider)?.stream &&
				getCustomApi(streamModel.api) !== undefined;
			const outbound = directContext ? (secretWire?.projectContext(context) ?? context) : context;
			const stream = withCredentialRedaction(isSecretsScannerEnabled(cfgSecretsEnabled.get(settings)), () =>
				settingsBoundStreamFn(streamModel, outbound, {
					...streamOptions,
					thinkingCapabilityDbPath: modelRegistry.modelsDbPath,
					onPayload:
						secretWire && !directContext
							? async (payload, model, signal) => {
									const project = secretWire.projectPayload(payload);
									const replacement = await streamOptions?.onPayload?.(payload, model, signal);
									const final = replacement === undefined ? payload : replacement;
									const projected = project(final);
									return projected === final ? replacement : projected;
								}
							: streamOptions?.onPayload,
					// An attempt a replay-safe retry discarded was sent and may be billed: journal it as its
					// own call so its tokens, cost and credits count, apart from the reply that replaced it.
					onDiscardedAttempt:
						streamOptions?.onDiscardedAttempt ??
						((message, reason) =>
							journalCompletion(sessionManager, { purpose: `stream-retry:${reason}`, usageOnly: true })?.(
								message,
							)),
				}),
			);
			if (!obfuscator) return stream;
			const scrub = (inner: AssistantMessageEventStream) =>
				obfuscator.withOutputRedaction(() => obfuscateProviderStream(obfuscator, inner, secretWire?.canonicalize));
			return stream instanceof Promise
				? stream.then(scrub, error => {
						throw obfuscator.withOutputRedaction(() => obfuscateProviderError(obfuscator, error));
					})
				: scrub(stream);
		};
		// Primary-agent (and its auto-learn capture twin) provider options read per
		// request, so `/settings` changes to budgets, Kimi format, or the Codex
		// websocket policy reach the next call without a session recreate.
		const primaryStreamFn: StreamFn = (streamModel, context, streamOptions) => {
			const kimiApiFormat = cfgProvidersKimiApiFormat.get(settings);
			return settingsAwareStreamFn(streamModel, context, {
				...streamOptions,
				thinkingBudgets: streamOptions?.thinkingBudgets ?? cfgThinkingBudgets.get(settings),
				kimiApiFormat: streamOptions?.kimiApiFormat ?? (kimiApiFormat === "auto" ? undefined : kimiApiFormat),
			});
		};
		// Prompt-cache warmer for the main agent loop only: refreshes the last
		// request through the same primary wrapper just before the entry would
		// expire, so long tool calls and idle gaps do not force a full-prefix
		// cache re-write, and bridges a wait that outgrows renting with
		// compaction. One-shot sessions opt out via `cacheWarming: "off"`.
		const cacheWarmingCap = options.cacheWarming ?? "idle";
		const cacheWarmer: CacheWarmer | undefined =
			cacheWarmingCap === "off"
				? undefined
				: new CacheWarmer({
						stream: (model, context, streamOptions) => primaryStreamFn(model, context, streamOptions),
						getPromptTokens: () => session.lastPromptTokens(),
						getMode: () => capCacheWarmingMode(cfgProvidersCacheWarming.get(settings), cacheWarmingCap),
						decide: event => extensionRunner.emitCacheWarmingDecision(event),
						bridge: {
							strategy: () => cfgProvidersCacheWarmingStrategy.get(settings),
							thresholdTokens: model =>
								resolveBridgeCompactionThreshold(
									model.contextWindow ?? 0,
									cfgProvidersCacheWarmingCompactPercent.get(settings),
									cfgProvidersCacheWarmingCompactTokens.get(settings),
								),
							estimate: promptTokens => session.bridgeCompactionEstimate(promptTokens),
							compact: () => session.startBridgeCompaction(),
						},
					});
		const transformToolCallArguments = (args: Record<string, unknown>): Record<string, unknown> => {
			const obfuscator = secrets.obfuscator;
			const safe = obfuscator?.obfuscates() ? obfuscateToolArguments(obfuscator, args) : args;
			const maxTimeout = cfgToolsMaxTimeout.get(settings);
			return maxTimeout > 0 && typeof safe.timeout === "number"
				? { ...safe, timeout: Math.min(safe.timeout, maxTimeout) }
				: safe;
		};
		const prepareToolExecutionArguments = (args: Record<string, unknown>, toolName: string, tool?: AgentTool) =>
			tool instanceof ExtensionToolWrapper ? args : prepareSecretArguments(secrets.obfuscator, args, toolName);
		const transformToolResult = (result: AgentToolResult<unknown>, _toolName: string, partial?: boolean) => {
			const obfuscator = secrets.obfuscator;
			const safe = obfuscator?.obfuscates() ? obfuscateToolResult(obfuscator, result) : result;
			// A streamed update of a running call is not yet masked by the extensions and never reaches the model.
			return options.boundToolResult && !partial ? options.boundToolResult(safe) : safe;
		};
		const sanitizeToolText = (text: string) => secrets.obfuscator?.obfuscate(text) ?? text;
		let mainRequestProvider: string | undefined;

		agent = new Agent({
			initialState: {
				systemPrompt,
				model,
				thinkingLevel: toReasoningEffort(effectiveThinkingLevel),
				disableReasoning: shouldDisableReasoning(effectiveThinkingLevel),
				tools: initialTools,
			},
			cwd,
			// Live cwd: `/move` updates SessionManager (and process cwd) without
			// reconstructing the Agent, so a static cwd would strand GitLab Duo Agent
			// namespace/project discovery on the original repo's git remote. Re-read it
			// per turn from the SessionManager.
			cwdResolver: () => sessionManager.getCwd(),
			convertToLlm: convertToLlmFinal,
			onPayload,
			onResponse,
			sessionId: providerSessionId,
			promptCacheKey: providerPromptCacheKey,
			deadline: options.deadline,
			transformContext,
			transformProviderContext,
			steeringMode: cfgSteeringMode.get(settings),
			followUpMode: cfgFollowUpMode.get(settings),
			interruptMode: cfgInterruptMode.get(settings),
			...cfgSampling.get(settings),
			getToolContext: tc => toolContextStore.getContext(tc),
			getApiKey: effectiveGetApiKey,
			streamFn: (streamModel, context, streamOptions) => {
				mainRequestProvider = undefined;
				options.assertDispatchModel?.(streamModel);
				// The loop checks the cap before each request, but a side request can finish
				// in between: refuse here, as this run's refusal, before announcing a dispatch.
				const refusal = currentCostGate()?.check();
				if (refusal) {
					session.reportCostCapRefusal(refusal);
					return Promise.reject(new CostCapError(refusal));
				}
				if (notifyFirstChatDispatch) {
					const cb = notifyFirstChatDispatch;
					notifyFirstChatDispatch = undefined;
					try {
						cb();
					} catch (error) {
						logger.warn("onFirstChatDispatch hook threw", {
							error: error instanceof Error ? error.message : String(error),
						});
					}
				}
				const externalThinking = false;
				const fallbackCreditRedemption = session?.consumeActiveFallbackCreditRedemption(streamModel);
				if (streamOptions?.promptCacheKey === undefined) session?.promoteTaskSiblingCandidate(streamModel);
				const merged: SimpleStreamOptions = {
					...streamOptions,
					promptCacheKey: streamOptions?.promptCacheKey ?? session?.getPromptCacheKeyForModel(streamModel),
					forceReasoningOff: externalThinking || streamOptions?.forceReasoningOff,
					omitDemotedReasoning: session?.omitsDemotedReasoning(streamModel) || streamOptions?.omitDemotedReasoning,
				};
				// The provider calls `onPayload` as it sends, past any wait for an in-flight
				// slot: the prompt cache entry's lifetime starts there, not here.
				const onPayload = merged.onPayload;
				mainRequestProvider = streamModel.provider;
				const stream = primaryStreamFn(streamModel, context, {
					...merged,
					...(fallbackCreditRedemption !== undefined ? { fallbackCreditRedemption } : {}),
					onPayload: (payload, payloadModel, signal) => {
						session.markPromptCacheDispatched(context);
						return onPayload?.(payload, payloadModel, signal);
					},
				});
				// A request that waited for a provider slot is checked again when it goes out.
				if (stream instanceof Promise) {
					stream.catch(error => {
						if (error instanceof CostCapError) session.reportCostCapRefusal(error.refusal);
					});
				}
				// Every request through this streamFn is this session's own main
				// loop (side-channel, advisor, and maintenance requests use
				// dedicated wrappers), so it owns the warmer. The replay omits the
				// one-shot fallback-credit redemption.
				session.startCacheWarming(streamModel, context, merged);
				return stream;
			},
			getCursorTools: () => (toolSession.toolCommands ? listToolCommands(toolSession.toolCommands) : []),
			transformToolCallArguments,
			prepareToolExecutionArguments,
			transformToolResult,
			sanitizeToolText,
			// A stray sloppy payload in plain text becomes a real edit tool call so
			// the normal pipeline (validation, approval, rendering) executes it.
			transformAssistantMessage: async (message, signal) => {
				if (cfgEditRecoverInlineEdits.get(settings)) {
					// The live tool is an ExtensionToolWrapper whose proxy forwards the
					// EditTool `mode` getter; a bridge/custom edit tool without a sloppy
					// mode (e.g. Cursor's replace-pinned pi_edit) never recovers.
					const editTool = agent.state.tools.find(tool => tool.name === "edit") as { mode?: EditMode } | undefined;
					if (editTool?.mode === "sloppy") {
						const recovered = recoverInlineSloppyEdit(message);
						if (recovered > 0) {
							logger.info("recovered inline sloppy edit payload into edit tool call", { regions: recovered });
						}
					}
				}
				const content = await session?.extensionRunner?.emitAssistantMessage(message, signal);
				if (content) {
					// Same-model Responses replay sends the captured payload items
					// verbatim; sync the rewrite into them or it never reaches the wire.
					const texts = content
						.filter((block): block is TextContent => block.type === "text")
						.map(block => block.text);
					const synced = syncOpenAIResponsesHistoryTexts(message.providerPayload, texts);
					message.content = content;
					if (synced) message.providerPayload = synced;
				}
				const obfuscator = secrets.obfuscator;
				if (obfuscator?.obfuscates()) {
					const safe = maskAssistantMessage(obfuscator, message);
					if (safe !== message) Object.assign(message, safe);
				}
			},
			// Recovery only fires on turns without tool calls and appends a new one,
			// so streamed calls (and their speculation sessions) are never rewritten.
			transformAssistantMessagePreservesToolCalls: true,
			resolveFallbackTool: resolveToolCommandTool,
			suggestFallbackToolNames: suggestToolCommandNames,
			intentTracing: intentTracingActive(settings),
			pruneToolDescriptions: resolveInlineToolDescriptors(),
			// Per request against the model actually requested, so `tools.format`
			// changes and model switches reach the next provider call.
			dialectResolver: dialectModel => resolveDialect(cfgToolsFormat.get(settings), dialectModel),
			abortOnFabricatedToolResult: cfgToolsAbortOnFabricatedResult.get(settings),
			getToolChoice: () => session?.nextToolChoiceDirective(),
			onToolChoiceUnavailable: () => session?.toolChoiceQueue.reject("unavailable"),
			telemetry: options.telemetry,
			appendOnlyContext: model
				? shouldEnableAppendOnlyContext(cfgProviderAppendOnlyContext.get(settings), model)
					? new AppendOnlyContextManager()
					: undefined
				: undefined,
		});
		agent.setStandbyTools(standbyTools(toolRegistry, initialToolNames));
		// The main Agent's issued provider is available before AgentSession accounts
		// for the finalized message, including errors synthesized after a stream throws.
		agent.subscribe(event => {
			if (event.type === "message_end" && event.message.role === "assistant" && mainRequestProvider !== undefined) {
				(event.message as typeof event.message & { [kUsageLimitRequestProvider]?: string })[
					kUsageLimitRequestProvider
				] = mainRequestProvider;
			} else if (event.type === "turn_end" || event.type === "agent_end") {
				mainRequestProvider = undefined;
			}
		});
		// Catalog rows carry the registry settings' extended-window opt-ins; this
		// session adopts every model with the window its own settings select (a
		// subagent with a compaction override must not inherit the parent's).
		agent.setModelResolver(next => modelRegistry.fitContextWindow(next, settings));

		cursorEventEmitter = event => agent.emitExternalEvent(event);

		// The retry role follows the explicit default entry, as the task executor records it,
		// so chain lookup prefers the role's chain while resume still restores this model as the default.
		const retryRole = options.modelRole ?? modelPatternRetryFallbackRole;
		const recordInitialModelChange = (initialModel: string) => {
			sessionManager.appendModelChange(initialModel);
			if (retryRole && retryRole !== "default") sessionManager.appendModelChange(initialModel, retryRole);
		};

		// Restore messages if session has existing data
		if (hasExistingSession) {
			const branch = sessionManager.getBranch();
			const restored =
				getReadableCompactionEntry(branch, model) === getReadableCompactionEntry(branch, undefined)
					? existingSession
					: sessionManager.buildSessionContext({ model });
			agent.replaceMessages(restored.messages);
			// Only an explicit role alias re-owns a resumed branch; any other explicit model
			// (subagent revival, SDK callers) keeps the role its history recorded.
			if (model && options.modelRole) recordInitialModelChange(formatModelStringWithRouting(model));
			if (persistInitialServiceTier) {
				sessionManager.appendServiceTierChange(
					Object.keys(initialServiceTierByFamily).length > 0 ? initialServiceTierByFamily : null,
				);
			}
		} else {
			// Save initial model, thinking level, and service tier for new sessions so they can be restored on resume.
			if (model) recordInitialModelChange(formatModelStringWithRouting(model));
			if (!autoThinking) {
				// Do not write the `auto` selector before the first turn resolves; auto
				// classification persists its concrete effort once a real user turn runs.
				sessionManager.appendThinkingLevelChange(effectiveThinkingLevel);
			}
			if (persistInitialServiceTier || Object.keys(initialServiceTierByFamily).length > 0) {
				sessionManager.appendServiceTierChange(
					Object.keys(initialServiceTierByFamily).length > 0 ? initialServiceTierByFamily : null,
				);
			}
		}

		let ownedMcpReload: Promise<unknown> = Promise.resolve();
		const owningMcpManager = ownedMcpManager;
		const reloadOwnedMcpServers = owningMcpManager
			? (): Promise<MCPLoadResult | undefined> => {
					const takesOverStartup = startDeferredMCPDiscovery && !initialMcpDiscovery && !startupMcpSuperseded;
					startupMcpSuperseded = true;
					const reload = async (): Promise<MCPLoadResult | undefined> => {
						await initialMcpDiscovery;
						// Dispose already ran its one disconnect; never spawn servers after it.
						if (session.isDisposed) return undefined;
						owningMcpManager.setCwd(sessionManager.getCwd());
						const result = await reconnectMCPServers(owningMcpManager, session, {
							...mcpDiscoverOptions,
							enableProjectConfig: cfgMcpEnableProjectConfig.get(settings),
							filterBrowser: false,
							builtinTransforms: resolveMCPTransformContext(settings, {
								evalActive: session.getActiveToolNames().includes("eval"),
							}),
							extensionRoots: buildSessionExtensionRoots(),
						});
						if (session.isDisposed) {
							await owningMcpManager.disconnectAll();
							return undefined;
						}
						applyMCPEnvironment(result);
						logMCPLoadErrors(result.errors);
						return result;
					};
					const next = ownedMcpReload.catch(() => {}).then(reload);
					ownedMcpReload = next;
					if (takesOverStartup) session.setPendingMCPDiscovery(next.then(() => {}));
					return next;
				}
			: undefined;
		if (!fullStartupModelCaches && modelGrantAdvertisementNeedsCatalog(settings)) {
			await hydrateFullStartupModelCaches();
		}
		session = new AgentSession({
			cacheWarmer,
			costGate: options.costGate,
			agent,
			thinkingLevel: autoThinking ? AUTO_THINKING : effectiveThinkingLevel,
			thinkingLevelCeiling: options.thinkingLevelCeiling,
			assertDispatchModel: options.assertDispatchModel,
			disableModelFallback: options.disableModelFallback,
			initialRetryFallback,
			deferRetryFallbackValidation: options.deferRetryFallbackValidation,
			prewalk,
			suppressAutoPrewalk: options.suppressAutoPrewalk,
			awaitingAssignment: options.awaitingAssignment,
			planYolo: options.planYolo,
			serviceTierByFamily: initialServiceTierByFamily,
			sessionManager,
			settings,
			additionalExtensionPaths: options.additionalExtensionPaths,
			extensionRoots: buildSessionExtensionRoots,
			preparedExtensions: extensionsResult.preparedExtensions,
			extensionPaths,
			disableExtensionDiscovery: options.disableExtensionDiscovery,
			autoApprove: options.autoApprove,
			scoutAllowedBySpawnPolicy: isScoutSpawnable(undefined, options.spawns ?? "*"),
			evalKernelOwnerId,
			// Children borrow their parent's manager but never dispose it.
			ownedAsyncJobManager: asyncJobManager,
			asyncJobManager: scopedAsyncJobManager,
			scopedModels: options.scopedModels,
			scopedModelsFromSettings: options.scopedModelsFromSettings,
			inheritedSessionAgents: options.inheritedSessionAgents,
			promptTemplates,
			slashCommands,
			extensionRunner,
			getEvalPreludes: () => [],
			evalToolSession: toolSession,
			customCommands: [],
			skills,
			skillWarnings,
			skillsReloadable: options.skills === undefined,
			skillsSettings: cfgSkills.get(settings),
			modelRegistry,
			allowSessionModelFallback: options.hasUI === true && options.allowSessionModelFallback !== false,
			interactivePrompts: options.interactivePrompts,
			rebindModelAfterDiscovery: options.model === undefined || options.rebindModelAfterDiscovery === true,
			toolRegistry,
			reconcileBrowserMcpFilter: mcpManager
				? async enabled => {
						await mcpManager.reconcileBrowserFilter(enabled);
						return mcpManager.getTools();
					}
				: undefined,
			restrictToolNames,
			allowRestrictedExtensionTools,
			memoryEnabled: !restrictToolNames,
			memoryAgentDir: agentDir,
			memoryTaskDepth: taskDepth,
			builtInToolNames: builtInRegistryToolNames,
			hasNativeTool: name => extensionRunner.hasNativeTool(name),
			mcpManagerToolNames: initialMcpManagerToolNames,
			transformContext,
			transformProviderContext,
			createAdvisorTransformProviderContext: () => createTransformProviderContext(),
			imageDescriptions,
			onPayload,
			onResponse,
			sideStreamFn: settingsAwareStreamFn,
			advisorStreamFn: settingsAwareStreamFn,
			convertToLlm: convertToLlmFinal,
			rebuildSystemPrompt,
			systemPromptSources,
			getToolCommandEntries: () => (toolSession.toolCommands ? toolCommandEntries(toolSession.toolCommands) : []),
			toolCommands: toolSession.toolCommands,
			presentationPinnedToolNames,
			bindsMcpToEval: () => false,
			evalBoundToolNames: [],
			setActiveToolNames: setSessionActiveToolNames,
			ensureGoalRegistered,
			reconcileSettingsGatedTools,
			getMcpServerInstructions: () => {
				const raw = readMcpServerInstructions();
				if (!raw || raw.size === 0) return raw;
				const out = new Map<string, string>();
				for (const [name, text] of raw) {
					out.set(
						name,
						text.length > MAX_MCP_INSTRUCTIONS_LENGTH ? text.slice(0, MAX_MCP_INSTRUCTIONS_LENGTH) : text,
					);
				}
				return out;
			},
			setMcpServerInstructionsSource: source => {
				hostMcpServerInstructions = source;
			},
			disconnectOwnedMcpManager: ownedMcpManager ? () => ownedMcpManager.disconnectAll() : undefined,
			reloadOwnedMcpServers,
			secrets,
			agentId: resolvedAgentId,
			agentKind,
			agentRegistry,
			providerSessionId: options.providerSessionId,
			accountPoolScope,
			providerPromptCacheKeySource,
			titleSystemPrompt: options.titleSystemPrompt,
			autoTitle: options.autoTitle === true && !isSubagentSession,
			fileMentions: options.fileMentions,
		});
		hasSession = true;
		credentialNoticeSession = session;
		session.registerSessionChangeCallback(() => {
			toolSession.state?.editStore?.close();
			toolSession.state = new ToolConversationState();
		});
		session.addRetainedMemoryRelease(() => getEditStore(toolSession).close());
		if (ownsAuthStorage) createAuthStorageSettingsSync(session, authStorage, modelRegistry);
		// One coalesced prompt rebuild for every prompt input (rule bucketing, the
		// `tools.format` catalog dialect, personality, …), so a bulk change rebuilds once.
		// The placeholder rule depends on policy, not on the active registry.
		cfgSystemPromptInputs.listen(session, async (next, previous) => {
			if (next.secretsEnabled !== previous.secretsEnabled) {
				try {
					await secrets.reconfigure();
				} catch (error) {
					logger.warn("Hide Secrets change not applied", { error: String(error) });
				}
			}
			if (session.isDisposed) return;
			try {
				await session.refreshBaseSystemPrompt();
			} catch (error) {
				session.emitNotice("error", `Failed to rebuild the system prompt after a settings change: ${error}`);
			}
		});
		// Agent-level tool-call switches: the loop snapshots them per prompt run, so a
		// change applies from the next run without splitting one response's schema/strip.
		// The prompt listener above republishes the intent-field guidance.
		cfgToolCallSwitches.listen(session, ({ abortOnFabricatedResult }) => {
			agent.intentTracing = intentTracingActive(settings);
			agent.abortOnFabricatedToolResult = abortOnFabricatedResult;
		});
		// Tool-gating settings add or remove the tools they gate and refresh the
		// prompt once per coalesced change. Restricted (structured) sessions keep the
		// exact host-provided tool list they were built with.
		if (!restrictToolNames) {
			const reconcileGatedTools = async (options?: { refreshPrompt?: boolean }): Promise<void> => {
				try {
					await session.reconcileBuiltinTools(options);
				} catch (error) {
					session.emitNotice("error", `Failed to apply tool settings: ${error}`);
				}
			};
			cfgSessionToolGates.listen(session, () => reconcileGatedTools());
			// `find.enabled: auto` follows the judge role; a role change only touches
			// the prompt when it actually adds or removes `find`.
			cfgModelRoles.listen(session, () => reconcileGatedTools({ refreshPrompt: false }));
		}
		// Extension factories normally register tools before session construction,
		// but Pi-compatible extensions may discover them asynchronously from a
		// session_start handler. Install those late registrations into the live
		// registry and serialize activation so no update can overwrite a sibling.
		const scheduledToolRegistrations = new WeakMap<RegisteredTool, Promise<void>>();
		const scheduleToolRegistration = (registered: RegisteredTool, signal?: AbortSignal): Promise<void> => {
			const scheduled = scheduledToolRegistrations.get(registered);
			if (scheduled) return scheduled;
			const activationSignal = signal ?? AbortSignal.timeout(EXTENSION_HANDLER_TIMEOUT_MS);

			const [wrapped] = wrapRegisteredTools([registered], extensionRunner);
			if (!wrapped) return Promise.resolve();
			const name = registered.definition.name;
			const liveTool = new ExtensionToolWrapper(wrapToolWithMetaNotice(wrapped), extensionRunner);
			// Capture ordinary extension precedence while the listener observes this exact registration.
			// A later same-name registration may replace the extension map before serialized activation runs.
			const isEffectiveRegistrant = extensionRunner.getRegisteredTool(name) === registered;
			const activation = session.runToolRegistryMutation(async () => {
				activationSignal.throwIfAborted();
				const existingTool = toolRegistry.get(name);
				const previousExtensionMcpTool = session.getExtensionMCPTool(name);
				const wasMcpManagerTool = session.hasMCPManagerTool(name);
				if (existingTool) {
					// RPC host tools and SDK custom tools retain their startup precedence when an
					// extension registers the same name later.
					if (session.hasRpcHostTool(name) || sdkCustomToolNames.has(name)) return;
					// Put the replacement first so same-origin MCP re-registration keeps it. Distinct MCP origins still
					// use the stable winner; ordinary tool collisions retain the extension runner's last-wins precedence.
					const competingTools = deduplicateMCPToolsByName([liveTool, existingTool]);
					if (competingTools.length === 1) {
						if (competingTools[0] !== liveTool) return;
					} else if (!isEffectiveRegistrant) {
						return;
					}
				} else if (!isEffectiveRegistrant) {
					return;
				}

				const enabled = session.getEnabledToolNames();
				const alreadyEnabled = enabled.includes(name);
				const explicitlyRequested = explicitlyRequestedToolNameSet?.has(name) === true;
				const mounted = session.getMountedToolCommandNames();
				const wasBuiltIn = builtInRegistryToolNames.has(name);
				// Restricted callers own the active list: an admitted late tool joins the
				// registry but activates only when named or already enabled.
				const activates = !restrictToolNames || explicitlyRequested || alreadyEnabled;
				toolRegistry.set(name, liveTool);
				builtInRegistryToolNames.delete(name);
				session.setToolBuiltIn(name, false);
				session.setExtensionMCPTool(name, liveTool);
				try {
					if ((registered.definition.defaultInactive || registered.definition.hidden) && !explicitlyRequested) {
						if (!alreadyEnabled) return;
						await session.setActiveToolPresentation(
							enabled.filter(enabledName => enabledName !== name),
							mounted.filter(mountedName => mountedName !== name),
							existingTool !== undefined,
							activationSignal,
						);
						return;
					}
					// Re-registration refreshes the implementation, but it must not reverse an
					// explicit setActiveTools() decision that disabled the previous definition.
					if ((existingTool && !alreadyEnabled) || !activates) return;
					const shouldMount =
						!explicitlyRequested &&
						toolSession.toolCommands !== undefined &&
						commandHostAvailable() &&
						enabled.includes("bash") &&
						isMountableAsToolCommand(liveTool);
					const nextMounted = shouldMount
						? mounted.includes(name)
							? mounted
							: [...mounted, name]
						: mounted.filter(mountedName => mountedName !== name);
					await session.setActiveToolPresentation(
						alreadyEnabled ? enabled : [...enabled, name],
						nextMounted,
						existingTool !== undefined,
						activationSignal,
					);
				} catch (error) {
					if (existingTool) {
						toolRegistry.set(name, existingTool);
					} else {
						toolRegistry.delete(name);
					}
					if (wasBuiltIn) builtInRegistryToolNames.add(name);
					session.setToolBuiltIn(name, wasBuiltIn);
					session.setExtensionMCPTool(name, previousExtensionMcpTool);
					session.setMCPManagerTool(name, wasMcpManagerTool);
					throw error;
				}
			}, activationSignal);
			scheduledToolRegistrations.set(registered, activation);
			return activation;
		};
		if (admitsExtensionTools) {
			const unsubscribeToolRegistrations = extensionRunner.onToolRegistered(scheduleToolRegistration);
			disposeCallbacks.add(unsubscribeToolRegistrations);

			// Close the construction race: a background registration can land after
			// the initial snapshot but before the live listener above is attached.
			for (const registered of extensionRunner.getAllRegisteredTools()) {
				if (!initialRegisteredTools.has(registered)) {
					await scheduleToolRegistration(registered);
				}
			}
		}
		if (agentKind === "main") {
			// Live skills/commands discovery settings: rediscover skills and file slash
			// commands, rebuild the prompt, and notify command pickers (TUI/RPC/ACP).
			// `disabledProviders` gates provider sources.
			cfgSkillsAndCommandsDiscovery.listen(session, () => session.refreshSkillsAndCommands());
			// Project scope: extensions and file custom tools follow the session cwd (`/move`,
			// cross-project resume) and the live `extensions` / `disabledExtensions` settings.
			// A governed extension whose source leaves the rediscovered set is suspended
			// (handlers, commands, tools, renderers, shortcuts, file fallbacks), a returning
			// source resumes, and a newly enabled source is imported and joins the live runner.
			// Modules are never unloaded. Governed = discoverable, from any cwd this session
			// was scoped to, with every `extensions` entry seen this session and nothing
			// disabled; caller-preloaded and inline extensions are never touched. Custom tools
			// load as one generation per cwd and only the session cwd's generation is active.
			let extensionReconcile: Promise<void> = Promise.resolve();
			const seenConfiguredExtensions = new Set(buildSessionExtensionRoots().configured);
			const governedExtensionsByScope = new Map<string, Set<string>>();
			// Sources already imported or attempted (startup failures were reported then);
			// deferred sources load through the session's deferred loader instead.
			const attemptedExtensionPaths = new Set(
				[
					...forwardableExtensionPaths,
					...deferredExtensionPaths,
					...extensionsResult.errors.map(failure => failure.path),
				].map(extensionPath => resolvePath(extensionPath, cwd)),
			);
			const discoverGovernedExtensions = async (
				roots: EffectiveExtensionRoots,
				scopeCwd: string,
			): Promise<Set<string>> => {
				const governedPaths = await discoverExtensionPaths(
					[...roots.explicit, ...seenConfiguredExtensions],
					scopeCwd,
					[],
				);
				return new Set(governedPaths.map(extensionPath => resolvePath(extensionPath, scopeCwd)));
			};
			const loadCustomToolGeneration = async (
				scopeCwd: string,
				scopeKey: string,
				roots: EffectiveExtensionRoots,
			): Promise<Extension | undefined> => {
				const paths = await discoverCustomToolPaths([], scopeCwd, agentDir, {
					ambient: roots.mode !== "explicit-only",
					extensionRoots: roots,
				});
				const loaded = await loadCustomTools(paths, scopeCwd, builtInToolNames);
				for (const { path: toolPath, error } of loaded.errors) {
					logger.error("Custom tool load failed", { path: toolPath, error });
				}
				const factory = createFileCustomToolsExtension(loaded.tools);
				const extension = factory
					? await loadExtensionFromFactory(
							factory,
							scopeCwd,
							eventBus,
							extensionsResult.runtime,
							customToolsSourceId(scopeKey),
						)
					: undefined;
				customToolGenerations.set(scopeKey, { extension, paths });
				return extension;
			};
			/** Republish the active extension and custom-tool sources children inherit. */
			const syncForwardedSources = (scopeKey: string): void => {
				const suspendedSources = new Set<string>();
				for (const extension of extensionRunner.getLoadedExtensions()) {
					if (!extensionRunner.isExtensionSuspended(extension.resolvedPath)) continue;
					suspendedSources.add(extension.path);
					suspendedSources.add(extension.resolvedPath);
				}
				extensionPaths.splice(
					0,
					extensionPaths.length,
					...forwardableExtensionPaths.filter(
						extensionPath =>
							!suspendedSources.has(extensionPath) && !suspendedSources.has(resolvePath(extensionPath, cwd)),
					),
				);
				extensionsResult.preparedExtensions?.splice(
					0,
					extensionsResult.preparedExtensions.length,
					...[...forwardablePreparedExtensions.values()].filter(
						prepared => !suspendedSources.has(prepared.resolvedPath),
					),
				);
				const generation = customToolGenerations.get(scopeKey);
				if (generation) toolSession.customToolPaths = generation.paths;
			};
			const reconcileProjectScope = async (): Promise<void> => {
				// Startup-deferred sources join first so a cwd change suspends them like the rest.
				await session.loadDeferredExtensions();
				const cwdNow = sessionManager.getCwd();
				const scopeKey = path.resolve(cwdNow);
				const roots = buildSessionExtensionRoots();
				const added: Extension[] = [];
				let governed: Set<string> | undefined;
				let enabled: Set<string> | undefined;
				// Explicit-only sessions (`--no-extensions`, trusted allowlists) ignore discovery and both settings.
				if (roots.mode !== "explicit-only") {
					for (const configured of roots.configured) seenConfiguredExtensions.add(configured);
					resetCapabilities();
					const startupScopeKey = path.resolve(cwd);
					const [scopeGoverned, startupGoverned, enabledPaths] = await Promise.all([
						discoverGovernedExtensions(roots, cwdNow),
						governedExtensionsByScope.has(startupScopeKey) || startupScopeKey === scopeKey
							? undefined
							: discoverGovernedExtensions(roots, cwd),
						discoverSessionExtensionPaths({ extensionRoots: () => roots }, cwdNow, settings),
					]);
					governedExtensionsByScope.set(scopeKey, scopeGoverned);
					if (startupGoverned) governedExtensionsByScope.set(startupScopeKey, startupGoverned);
					governed = new Set([...governedExtensionsByScope.values()].flatMap(scope => [...scope]));
					enabled = new Set(enabledPaths.map(extensionPath => resolvePath(extensionPath, cwdNow)));
					const loadedPaths = new Set(
						extensionRunner.getLoadedExtensions().map(extension => extension.resolvedPath),
					);
					const unloaded = [...enabled].filter(
						extensionPath => !loadedPaths.has(extensionPath) && !attemptedExtensionPaths.has(extensionPath),
					);
					if (unloaded.length > 0) {
						for (const extensionPath of unloaded) attemptedExtensionPaths.add(extensionPath);
						const runtime = extensionsResult.runtime;
						const loaded = await loadExtensions(unloaded, cwdNow, eventBus, runtime);
						for (const { path: extensionPath, error } of loaded.errors) {
							logger.error("Failed to load extension", { path: extensionPath, error });
						}
						for (const message of formatExtensionLoadNotifications(loaded.errors)) {
							session.emitNotice("warning", message, "extensions");
						}
						for (const { name, config, sourceId } of runtime.pendingProviderRegistrations.splice(0)) {
							modelRegistry.registerProvider(name, config, sourceId);
						}
						for (const prepared of loaded.preparedExtensions ?? []) {
							forwardablePreparedExtensions.set(prepared.resolvedPath, prepared);
						}
						forwardableExtensionPaths.push(...loaded.extensions.map(extension => extension.resolvedPath));
						added.push(...loaded.extensions);
						// Tools, commands and handlers join the live session; shortcuts, renderers,
						// link schemes and composer shapes are wired into the UI only at startup.
						const needsRestart = loaded.extensions
							.filter(
								extension =>
									extension.shortcuts.size > 0 ||
									extension.composerShapes.size > 0 ||
									extension.assistantTextRenderers.length > 0 ||
									extension.assistantThinkingRenderers.length > 0 ||
									extension.linkSchemes.length > 0 ||
									extension.messageRenderers.size > 0,
							)
							.map(extension => extension.path);
						if (needsRestart.length > 0) {
							session.emitNotice(
								"warning",
								`Loaded extensions that register shortcuts or renderers; restart omp to enable those parts: ${needsRestart.join(", ")}`,
								"extensions",
							);
						}
					}
				}
				if (!restrictToolNames && !customToolGenerations.has(scopeKey)) {
					const generation = await loadCustomToolGeneration(cwdNow, scopeKey, roots);
					if (generation) added.push(generation);
				}
				if (session.isDisposed) return;
				// Join before suspending so a tool both scopes define swaps implementations in
				// place and keeps its selection instead of being dropped and re-added.
				await extensionRunner.addExtensions(added);
				const activeGeneration = customToolGenerations.get(scopeKey)?.extension;
				const generations = new Set<Extension>();
				for (const { extension } of customToolGenerations.values()) if (extension) generations.add(extension);
				const { suspended, resumed } = extensionRunner.setSuspendedExtensions(extension =>
					generations.has(extension)
						? extension !== activeGeneration
						: governed !== undefined &&
							enabled !== undefined &&
							governed.has(extension.resolvedPath) &&
							!enabled.has(extension.resolvedPath),
				);
				syncForwardedSources(scopeKey);
				if (restrictToolNames) return;
				const suspendedToolNames = new Set(suspended.flatMap(extension => [...extension.tools.keys()]));
				const resumedToolNames = new Set(resumed.flatMap(extension => [...extension.tools.keys()]));
				for (const name of new Set([...suspendedToolNames, ...resumedToolNames])) {
					// RPC host, SDK custom, and MCP manager tools keep precedence over extension tools.
					if (session.hasRpcHostTool(name) || sdkCustomToolNames.has(name) || session.hasMCPManagerTool(name)) {
						continue;
					}
					const effective = extensionRunner.getRegisteredTool(name);
					if (effective) {
						// Re-run activation for the surviving registrant, bypassing the once-per-tool cache.
						scheduledToolRegistrations.delete(effective);
						await scheduleToolRegistration(effective);
						continue;
					}
					if (!suspendedToolNames.has(name)) continue;
					await session.runToolRegistryMutation(async () => {
						const enabledTools = session.getEnabledToolNames();
						const mounted = session.getMountedToolCommandNames();
						const native = nativeToolsByName.get(name);
						session.setExtensionMCPTool(name, undefined);
						if (native) {
							// The suspended extension overrode a built-in: restore the native tool.
							toolRegistry.set(name, new ExtensionToolWrapper(native, extensionRunner));
							builtInRegistryToolNames.add(name);
							session.setToolBuiltIn(name, true);
							await session.setActiveToolPresentation(enabledTools, mounted, true);
							return;
						}
						toolRegistry.delete(name);
						await session.setActiveToolPresentation(
							enabledTools.filter(enabledName => enabledName !== name),
							mounted.filter(mountedName => mountedName !== name),
						);
					});
				}
			};
			const queueProjectScopeReconcile = (): Promise<void> => {
				const next = extensionReconcile.catch(() => {}).then(reconcileProjectScope);
				extensionReconcile = next;
				return next;
			};
			cfgExtensionSources.listen(session, () =>
				queueProjectScopeReconcile().then(() => session.refreshSkillsAndCommands()),
			);
			session.setProjectScopeRefresher(async () => {
				await refreshAgentDiscovery(sessionManager.getCwd(), buildSessionExtensionRoots());
				await queueProjectScopeReconcile();
				if (!reloadOwnedMcpServers || session.isDisposed) return;
				// Servers reconnect in the background; turns wait for them, bounded, like startup.
				session.setPendingMCPDiscovery(
					session.reloadMCPServers().then(
						() => {},
						error => {
							logger.error("MCP reload after cwd change failed", {
								error: error instanceof Error ? error.message : String(error),
							});
						},
					),
				);
			});
		}
		session.yieldQueue.register<McpNotificationEntry>("mcp-notification", {
			build: buildMcpNotificationBatchMessage,
		});

		// Attach the live session to the pre-registered ref so peers can route IRC
		// messages here. Refresh sessionFile in case it was unavailable at pre-register
		// time. The dispose wrapper below unregisters on teardown (unless parked).
		if (
			!registeredAgentRef ||
			!agentRegistry.attachSession(
				resolvedAgentId,
				session,
				sessionManager.getSessionFile() ?? null,
				registeredAgentRef,
			) ||
			!agentRegistry.setStatus(resolvedAgentId, "running", registeredAgentRef)
		) {
			throw new Error(`Agent "${resolvedAgentId}" was replaced during session initialization.`);
		}
		hasRegistered = true;
		// MCP notification bridge cleanup — assigned when the bridge is wired below,
		// invoked from the dispose wrapper AND registered as a postmortem so both
		// explicit-dispose (SDK embedders that reuse the process across sessions) and
		// process-exit paths tear the listener down. Nulled after use so the closure
		// graph (`extensionRunner`, `session`) can be GC'd instead of retained by the
		// process-global postmortem list.
		let unsubscribeMcpNotifications: (() => void) | undefined;
		let unregisterMcpPostmortem: (() => void) | undefined;

		{
			const originalDispose = session.dispose.bind(session);
			let tinyClientReleased = false;
			session.dispose = async (disposeOptions?: AgentSessionDisposeOptions) => {
				try {
					// Reject new session work (eval starts) the moment disposal
					// begins — the lifecycle await below opens an async gap before
					// AgentSession.dispose() would otherwise set its guards.
					session.beginDispose();
					if (agentKind === "main") {
						await AgentLifecycleManager.global().dispose();
					}
					await originalDispose(disposeOptions);
				} finally {
					// The tiny-model client is a process singleton shared by every session.
					// Only the session that owns process state drops its connections, once:
					// that fails every request still in flight, and a repeat dispose must not
					// cancel requests other sessions made since.
					if (bindsProcessState && !tinyClientReleased) {
						tinyClientReleased = true;
						try {
							await shutdownTinyTitleClient();
						} catch (error) {
							logger.warn("Session dispose: tiny-model client shutdown failed", { error: String(error) });
						}
					}
					unregisterUnlessParked();
					unsubscribeCredentialDisabled();
					unbindSessionEffects?.();
					restoreProviderToggles?.();
					unsubscribeMcpNotifications?.();
					unregisterMcpPostmortem?.();
					try {
						for (const callback of disposeCallbacks) callback();
					} finally {
						disposeCallbacks.clear();
					}
					// Drop refs so the process-global postmortem list doesn't retain
					// the bridge closure past explicit dispose.
					unsubscribeMcpNotifications = undefined;
					unregisterMcpPostmortem = undefined;
				}
			};
		}

		// Re-applied live on `mcp.shared` changes; attached servers stay where they
		// are until they are reconnected.
		if (sharedMcp && enableMCP) cfgMcpShared.listen(session, shared => sharedMcp.set(shared));
		const lspServers: CreateAgentSessionResult["lspServers"] = undefined;

		// MCP manager wiring has two ownership models:
		//   * Single-slot callbacks (tools/prompts/resources changed) — exactly one
		//     owner per manager. When reusing a parent's manager (subagent path,
		//     see task/executor.ts), the parent already owns these slots so we
		//     MUST NOT overwrite them. Guarded by `!options.mcpManager`.
		//   * Notification listener — multi-listener by design. Every session with
		//     an MCP manager (fresh OR reused) needs its own bridge to its own
		//     `extensionRunner` so extensions loaded in that session receive frames.
		//     Guarded only by `mcpManager` (see the second `if` below).
		if (ownedMcpManager) {
			const ownedManager = ownedMcpManager;
			ownedMcpManager.setOnToolsChanged(async tools => {
				try {
					await session.refreshMCPTools(tools);
				} catch (error) {
					logger.warn("MCP tool refresh failed", {
						error: error instanceof Error ? error.message : String(error),
					});
				}
			});
			// Wire prompt refresh → rebuild MCP prompt slash commands
			ownedMcpManager.setOnPromptsChanged(serverName => {
				const promptCommands = buildMCPPromptCommands(ownedManager);
				session.setMCPPromptCommands(promptCommands);
				logger.debug("MCP prompt commands refreshed", { path: `mcp:${serverName}` });
			});
			const notificationDebounceTimers = new Map<string, Timer>();
			const clearDebounceTimers = () => {
				for (const timer of notificationDebounceTimers.values()) clearTimeout(timer);
				notificationDebounceTimers.clear();
			};
			// Cancel on dispose: the process-global postmortem list would otherwise pin
			// this closure's scope (and with it the whole session) forever.
			const unregisterDebounceCleanup = postmortem.register("mcp-notification-cleanup", clearDebounceTimers);
			disposeCallbacks.add(() => {
				clearDebounceTimers();
				unregisterDebounceCleanup();
			});
			ownedMcpManager.setOnResourcesChanged((serverName, uri) => {
				logger.debug("MCP resources changed", { path: `mcp:${serverName}`, uri });
				if (!cfgMcpNotifications.get(settings)) return;
				const debounceMs = cfgMcpNotificationDebounceMs.get(settings);
				const key = `${serverName}:${uri}`;
				const existing = notificationDebounceTimers.get(key);
				if (existing) clearTimeout(existing);
				notificationDebounceTimers.set(
					key,
					setTimeout(() => {
						notificationDebounceTimers.delete(key);
						// Re-check: user may have disabled notifications during the debounce window
						if (!cfgMcpNotifications.get(settings)) return;
						session.yieldQueue.enqueue<McpNotificationEntry>("mcp-notification", { serverName, uri });
					}, debounceMs),
				);
			});
			// Live resource subscribe/unsubscribe as `mcp.notifications` flips.
			cfgMcpNotifications.listen(session, enabled => ownedManager.setNotificationsEnabled(enabled));
		}

		if (mcpManager) {
			// Bridge server-initiated notifications to this session's extension
			// handlers. Multi-listener registration: fresh-manager and reused-manager
			// sessions both install their own listener here, so a subagent's
			// extensions get frames even though the parent owns the single-slot
			// tool/prompt/resource callbacks above. MCPManager fires known
			// list/update refreshes internally, then invokes all registered
			// listeners with (server, method, params) for every frame (including
			// server-custom methods). Two-layer buffering protects the startup
			// race: MCPManager buffers frames received before the first
			// `addNotificationListener` subscriber (drains here); ExtensionRunner
			// buffers frames received before `initialize()` and drains them on
			// init. Both drop-oldest under pressure at cap 100.
			unsubscribeMcpNotifications = mcpManager.addNotificationListener((server, method, params) => {
				void extensionRunner.emitMcpNotification({ server, method, params });
			});
			// postmortem.register returns a cancel function; capture it so explicit
			// session.dispose can remove this from the global list (see finally above).
			unregisterMcpPostmortem = postmortem.register("mcp-notification-listener-cleanup", () =>
				unsubscribeMcpNotifications?.(),
			);
		}

		if (ownedMcpManager) {
			// The owning session keeps project `.mcp.json` servers in step with
			// `mcp.enableProjectConfig` without a `/mcp reload`.
			const ownedMCPManager = ownedMcpManager;
			const owningSession = session;
			cfgMcpEnableProjectConfig.listen(owningSession, async enabled => {
				if (owningSession.isDisposed) return;
				await ownedMCPManager.reconcileProjectConfig(enabled);
				if (owningSession.isDisposed) return;
				await owningSession.refreshMCPTools(ownedMCPManager.getTools());
			});
		}

		if (ownedMcpManager && !deferMCPDiscoveryForUI) {
			const currentMcpManagerTools = ownedMcpManager.getTools();
			let sameMcpManagerTools = currentMcpManagerTools.length === initialMcpManagerTools.length;
			for (let i = 0; sameMcpManagerTools && i < currentMcpManagerTools.length; i++) {
				sameMcpManagerTools = currentMcpManagerTools[i] === initialMcpManagerTools[i];
			}
			if (!sameMcpManagerTools) {
				await session.refreshMCPTools(currentMcpManagerTools);
			}
		}

		if (deferredExtensionPaths.length > 0) {
			const forwardedPreparedExtensions = extensionsResult.preparedExtensions ?? [];
			const runtime = extensionsResult.runtime;
			session.setDeferredExtensionLoader(async () => {
				const loaded = await logger.time(
					"loadDeferredExtensions",
					loadExtensions,
					[...deferredExtensionPaths],
					cwd,
					eventBus,
					runtime,
				);
				const storage = settings.getStorage();
				if (storage) await recordStartupVerdicts(storage, loaded.extensions);
				for (const { path, error } of loaded.errors) logger.error("Failed to load extension", { path, error });
				for (const message of formatExtensionLoadNotifications(loaded.errors)) {
					session.emitNotice("warning", message, "extensions");
				}
				if (session.isDisposed) return;
				// Providers queue until the runner is initialized; drain them as session creation does.
				for (const { name, config, sourceId } of runtime.pendingProviderRegistrations.splice(0)) {
					modelRegistry.registerProvider(name, config, sourceId);
				}
				const deferredPrepared = loaded.preparedExtensions ?? [];
				const deferredPaths = loaded.extensions.map(extension => extension.resolvedPath);
				forwardedPreparedExtensions.push(...deferredPrepared);
				extensionPaths.push(...deferredPaths);
				for (const prepared of deferredPrepared) forwardablePreparedExtensions.set(prepared.resolvedPath, prepared);
				forwardableExtensionPaths.push(...deferredPaths);
				await extensionRunner.addExtensions(loaded.extensions);
			});
		}
		if (startDeferredMCPDiscovery) {
			const startDiscovery = startDeferredMCPDiscovery.bind(undefined, session);
			session.setPendingMCPDiscovery(options.deferInteractiveStartupWork ? startDiscovery : startDiscovery());
		}

		startupCleanup.move();
		return {
			session,
			extensionsResult,
			setToolUIContext,
			mcpManager: ownedMcpManager ?? (mcpManager instanceof MCPManager ? mcpManager : undefined),
			modelFallbackMessage,
			lspServers,
			startBackgroundModelDiscovery: startRuntimeDiscovery,
			hydrateDeferredModelCaches: fullStartupModelCaches === undefined ? hydrateFullStartupModelCaches : undefined,
			startDeferredInteractiveWork: options.deferInteractiveStartupWork
				? () => {
						if (session.isDisposed) return;
						session.startPendingMCPDiscovery();
					}
				: undefined,
			eventBus,
			subagentEventBus,
		};
	} catch (error) {
		try {
			if (hasSession) {
				await session.dispose();
				if (hasRegistered) unregisterUnlessParked();
			} else {
				if (hasRegistered) unregisterUnlessParked();
				if (asyncJobManager) {
					if (AsyncJobManager.instance() === asyncJobManager) {
						AsyncJobManager.setInstance(undefined);
					}
					await asyncJobManager.dispose({ timeoutMs: 3_000 });
				}
				if (ownsAuthStorage) authStorage.close();
			}
		} catch (cleanupError) {
			logger.warn("Failed to clean up createAgentSession resources after startup error", {
				error: cleanupError instanceof Error ? cleanupError.message : String(cleanupError),
			});
		}
		throw error;
	}
}
