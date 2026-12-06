import { z } from 'zod';
export const roleSchema = z.enum(['admin','member','viewer']);
export type Role = z.infer<typeof roleSchema>;
/** `GET /api/v3/me`: the user, the credential in use (`session` or `api_key`, with its scope) and, for browser sessions, the CSRF token. */
export const meSchema = z.object({user:z.object({id:z.string().uuid(),email:z.string(),display_name:z.string(),role:roleSchema,created_at:z.string()}),credential:z.object({kind:z.enum(['session','api_key']),scope:z.enum(['read','control','admin'])}),csrf_token:z.string().nullish()});
export type Me = z.infer<typeof meSchema>;
/** An instance user (`GET /api/v3/members`); `id` is the user id. */
export const memberSchema = z.object({id:z.string().uuid(),email:z.string(),display_name:z.string(),role:roleSchema,version:z.number().int(),disabled_at:z.string().nullish(),created_at:z.string(),last_sign_in_at:z.string().nullish()});
export type Member = z.infer<typeof memberSchema>;
export const channelSchema = z.object({id:z.string().uuid(),name:z.string(),is_default:z.boolean().optional(),read_position:z.string().regex(/^\d+$/).optional(),last_position:z.string().regex(/^\d+$/).optional(),unread_count:z.string().or(z.number()).optional()});
export const messageSchema = z.object({id:z.string().uuid(),channel_id:z.string().uuid(),author_id:z.string().uuid(),author_name:z.string(),body:z.string(),reply_to:z.string().uuid().nullish(),version:z.number().int().positive(),position:z.string().regex(/^\d+$/),created_at:z.string(),edited_at:z.string().nullish(),deleted_at:z.string().nullish()});
export type ChatMessage = z.infer<typeof messageSchema>;
export const channelSnapshot = z.object({channel:channelSchema,messages:z.array(messageSchema),cursor:z.string(),has_more:z.boolean().optional(),next_before:z.string().nullish()});
export const channelListSchema=z.object({channels:z.array(channelSchema),has_more:z.boolean(),next_after:z.string().nullish()});
export const boardSchema = z.object({id:z.string(),name:z.string()});
export const boardListSchema=z.object({boards:z.array(boardSchema),has_more:z.boolean(),next_after:z.string().nullish()});
export const columnSchema = z.object({id:z.string().uuid(),name:z.string(),version:z.number().int().positive(),rank:z.string().regex(/^-?\d+$/).optional()});
export const checklistSchema = z.object({id:z.string(),text:z.string(),checked:z.boolean()});
export const noteSchema = z.object({id:z.string().uuid(),board_id:z.string().uuid(),column_id:z.string().uuid(),title:z.string(),body:z.string(),color:z.string(),x:z.number().finite(),y:z.number().finite(),width:z.number().finite().positive(),height:z.number().finite().positive(),rank:z.string().regex(/^-?\d+$/),version:z.number().int().positive(),placement_version:z.number().int().positive(),assignee_id:z.string().uuid().nullish(),due_date:z.string().nullish(),labels:z.array(z.string()),checklist:z.array(checklistSchema),archived:z.boolean()});
export type Note = z.infer<typeof noteSchema>;
export const boardSnapshot = z.object({board:boardSchema,columns:z.array(columnSchema),notes:z.array(noteSchema),cursor:z.string(),has_more:z.boolean(),next_before:z.string().nullish()});
export const noteDetail = z.object({note:noteSchema,cursor:z.string().regex(/^\d+$/).optional(),comments:z.array(z.object({id:z.string(),author_name:z.string(),body:z.string(),created_at:z.string()})),links:z.object({messages:z.array(messageSchema),sessions:z.array(z.object({id:z.string(),title:z.string(),bot_id:z.string().uuid()}))})});
export const policySchema = z.object({allow_provision:z.boolean(),allow_write:z.boolean(),allow_shell:z.boolean(),allow_publish:z.boolean(),allow_public_preview:z.boolean()});
export const sessionModeSchema = z.enum(['default','plan']);
export const sessionSchema = z.object({id:z.string().uuid(),user_id:z.string().uuid().nullish(),title:z.string(),provider:z.string().nullish(),model:z.string().nullish(),workspace_id:z.string().uuid().nullish(),bot_id:z.string().uuid(),task_id:z.string().uuid().nullish(),archived:z.boolean(),policy:policySchema,mode:sessionModeSchema,auto_approve:z.boolean().default(false),created_at:z.string(),updated_at:z.string(),run_status:z.string().nullish()});
/** Another session's working-tree lease: `active`, `unreconciled` (awaiting reconciliation of `run_id`'s unresolved operations) or `idle`. */
export const leaseHolderSchema = z.object({session_id:z.string().uuid(),holder:z.string(),run_id:z.string().uuid().nullish()});
/** A checkout in the bot's shared workspace; `repo` is `null` for the unpublished `app` directory. */
export const checkoutSchema = z.object({repo:z.string().nullable(),dir:z.string(),branch:z.string().nullish(),default_branch:z.string().nullish(),lease_session_id:z.string().uuid().nullish(),lease:leaseHolderSchema.nullish()});
export const checkoutsSchema = z.array(checkoutSchema);
/** A bot's persistent Buildr workspace shared by its Agent Chat sessions (`null` when none). `can_release_leases`: the caller is the bot's owner or an admin. */
export const botWorkspaceSchema = z.object({workspace_id:z.string().uuid(),created_at:z.string(),created_by_session:z.string().uuid(),current_connection:z.boolean(),status:z.string().nullish(),status_error:z.string().nullish(),can_release_leases:z.boolean().optional(),
 checkouts:z.array(z.object({repo:z.string().nullable(),dir:z.string(),default_branch:z.string().nullish(),created_by_session:z.string().uuid(),lease_session_id:z.string().uuid().nullish(),lease_session_title:z.string().nullish(),lease:leaseHolderSchema.nullish(),branches:z.array(z.string())})),
 sessions:z.array(z.object({id:z.string().uuid(),title:z.string()}))}).nullable();
export type BotWorkspace = NonNullable<z.infer<typeof botWorkspaceSchema>>;
/** The result of force-releasing a checkout lease (`POST /api/v3/bots/{bot_id}/workspace/release-lease`). */
export const leaseReleaseSchema = z.object({workspace_id:z.string().uuid().optional(),repo:z.string().nullish(),dir:z.string(),previous_session_id:z.string().uuid(),cancelled_run_ids:z.array(z.string().uuid()),stopping_run_ids:z.array(z.string().uuid()),abandoned:z.array(z.object({run_id:z.string().uuid(),tool_call_id:z.string(),tool:z.string()})),dirty:z.boolean().nullable(),message:z.string()});
/** A session's tool call whose outcome was never confirmed (`GET /sessions/{id}/unresolved`); the user resolves it as happened or not. */
export const unresolvedOperationSchema = z.object({run_id:z.string().uuid(),run_status:z.string(),tool_call_id:z.string(),tool:z.string(),arguments:z.unknown(),detail:z.string().nullish(),created_at:z.string()});
export type UnresolvedOperation = z.infer<typeof unresolvedOperationSchema>;
export type Session = z.infer<typeof sessionSchema>;
export const todoStatusSchema = z.enum(['pending','in_progress','completed','abandoned','blocked']);
export type TodoStatus = z.infer<typeof todoStatusSchema>;
export const todoTaskSchema = z.object({content:z.string(),status:todoStatusSchema,blocker:z.string().nullish()});
export type TodoTask = z.infer<typeof todoTaskSchema>;
export const todoPhaseSchema = z.object({name:z.string(),tasks:z.array(todoTaskSchema)});
export type TodoPhase = z.infer<typeof todoPhaseSchema>;
/** Live todo list of a session (server process memory; `revision` guards user edits). */
export const todoStateSchema = z.object({phases:z.array(todoPhaseSchema),revision:z.number().int().nonnegative()});
export type TodoState = z.infer<typeof todoStateSchema>;
export const planStatusSchema = z.enum(['pending','approved','consumed','denied','expired']);
export const planSchema = z.object({approval_id:z.string().uuid(),run_id:z.string().uuid(),call_id:z.string(),title:z.string(),body:z.string(),status:planStatusSchema,note:z.string().nullish(),created_at:z.string(),resolved_by:z.string().uuid().nullish()});
export type Plan = z.infer<typeof planSchema>;
export const planListSchema = z.array(planSchema);
export const skillSummarySchema = z.object({name:z.string(),description:z.string(),source:z.enum(['account','repository']),hidden:z.boolean(),owner_id:z.string().uuid().nullish(),owner_name:z.string().nullish()});
export type SkillSummary = z.infer<typeof skillSummarySchema>;
export const skillSummaryListSchema = z.array(skillSummarySchema);
/** `GET /api/v3/models`: curated providers plus, when connected, the ChatGPT plan (`chatgpt`, its account's own models; `notice` explains when it cannot be used or listed). */
export const modelCatalogSchema = z.object({default_provider:z.string(),default_model:z.string(),providers:z.array(z.object({id:z.string(),name:z.string(),configured:z.boolean(),notice:z.string().nullish(),models:z.array(z.object({id:z.string(),name:z.string()}))}))});
export type ModelCatalog = z.infer<typeof modelCatalogSchema>;
/** Every user sees every bot; `created_by` is the user who created it (it may manage the bot while it holds member or admin authority). */
export const botSchema = z.object({id:z.string().uuid(),name:z.string(),color:z.string(),created_by:z.string().uuid().nullish(),created_at:z.string(),updated_at:z.string()});
export type Bot = z.infer<typeof botSchema>;
export const botListSchema=z.object({bots:z.array(botSchema),has_more:z.boolean()});
export const secretSchema=z.object({id:z.string().uuid(),name:z.string(),metadata:z.record(z.unknown()),key_version:z.number().int().positive(),created_at:z.string(),updated_at:z.string()});
export const secretListSchema=z.array(secretSchema);
export const secretGrantSchema=z.object({id:z.string().uuid(),scope:z.enum(['metadata','use']),expires_at:z.string().nullish(),created_at:z.string()});
/** A live instance connection; `metadata` is non-secret (a `chatgpt` connection's account, status and models). */
export const integrationSchema = z.object({id:z.string(),kind:z.string(),name:z.string(),version:z.number(),created_at:z.string(),metadata:z.record(z.unknown()).default({})});
export type Integration = z.infer<typeof integrationSchema>;
/** Eval-suite runs uploaded by `starkbot-evals suite`; `results` is its results.json (partial while running).
 * The server marks a `running` run `abandoned` once its harness stops reporting; `reason` explains `abandoned`/`error`. */
export const evalStatusSchema = z.enum(['running','passed','failed','error','abandoned']);
export type EvalStatus = z.infer<typeof evalStatusSchema>;
const evalTokensSchema = z.object({input_tokens:z.number().nullish(),output_tokens:z.number().nullish(),total_tokens:z.number().nullish()}).passthrough();
export const evalTotalsSchema = z.object({cases:z.number().nullish(),passed:z.number().nullish(),failed:z.number().nullish(),pass_rate:z.number().nullish(),score:z.number().nullish(),attempts:z.number().nullish(),planned_attempts:z.number().nullish()}).passthrough();
export const evalRunSummarySchema = z.object({id:z.string().uuid(),suite:z.string(),status:evalStatusSchema,reason:z.string().nullish(),totals:evalTotalsSchema.nullish(),jev_usage:evalTokensSchema.nullish(),created_at:z.string(),updated_at:z.string()});
export type EvalRunSummary = z.infer<typeof evalRunSummarySchema>;
export const evalRunListSchema = z.array(evalRunSummarySchema);
export const evalQuestionSchema = z.object({id:z.string(),kind:z.string(),value:z.number(),requirement:z.string(),passed:z.boolean(),answer:z.unknown()});
export type EvalQuestion = z.infer<typeof evalQuestionSchema>;
export const evalAttemptSchema = z.object({attempt:z.number(),session_id:z.string().uuid().nullish(),session_url:z.string().nullish(),runs:z.array(z.object({run_id:z.string(),status:z.string(),error:z.string().nullish()})).default([]),final_text:z.string().default(''),error:z.string().nullish(),tools_called:z.array(z.string()).default([]),approvals:z.array(z.object({tool:z.string().nullish(),decision:z.string().nullish(),run_id:z.string().nullish(),arguments:z.unknown()}).passthrough()).default([]),usage:evalTokensSchema.nullish(),duration_ms:z.number().nullish(),notes:z.array(z.string()).default([]),judgment:z.object({model:z.string(),passed:z.boolean(),score:z.number(),questions:z.array(evalQuestionSchema),input_tokens:z.number(),output_tokens:z.number()}).nullish(),judge_error:z.string().nullish()});
export type EvalAttempt = z.infer<typeof evalAttemptSchema>;
export const evalCaseSchema = z.object({id:z.string(),prompt:z.string().nullish(),passed:z.boolean().nullish(),score:z.number().nullish(),consensus:z.object({runs:z.number(),required:z.number(),passed:z.number().nullish()}).nullish(),error:z.string().nullish(),failed_assertions:z.array(z.object({description:z.string(),message:z.string().nullish()})).default([]),reference:z.string().nullish(),attempts:z.array(evalAttemptSchema).default([])});
export type EvalCase = z.infer<typeof evalCaseSchema>;
export const evalBaselineSchema = z.object({regressions:z.array(z.string()).default([]),newly_passing:z.array(z.string()).default([]),added:z.array(z.string()).default([]),removed:z.array(z.string()).default([]),score_delta:z.number().nullish(),pass_rate_delta:z.number().nullish()});
export const evalRunSchema = z.object({id:z.string().uuid(),bot_id:z.string().uuid(),suite:z.string(),status:evalStatusSchema,reason:z.string().nullish(),created_by:z.string().uuid().nullish(),created_at:z.string(),updated_at:z.string(),
 results:z.object({suite:z.string().nullish(),timestamp:z.string().nullish(),target:z.object({url:z.string().nullish(),bot_id:z.string().nullish()}).passthrough().nullish(),totals:evalTotalsSchema,agent_usage:evalTokensSchema.nullish(),jev_usage:evalTokensSchema.nullish(),baseline:evalBaselineSchema.nullish(),error:z.string().nullish(),cases:z.array(evalCaseSchema)}).passthrough()});
export type EvalRun = z.infer<typeof evalRunSchema>;
export const toolSchema = z.object({id:z.string(),name:z.string(),arguments:z.unknown()});
export type ToolCall = z.infer<typeof toolSchema>;
export const transcriptEntrySchema = z.object({role:z.string(),text:z.string(),tool_calls:z.array(toolSchema).default([]),tool_call_id:z.string().nullish(),is_error:z.boolean().default(false),user_id:z.string().nullish(),author_name:z.string().nullish(),invoke_skill:z.string().nullish()});
export type TranscriptEntry = z.infer<typeof transcriptEntrySchema>;
export const transcriptSchema = z.array(transcriptEntrySchema);
export const runSchema = z.object({id:z.string().uuid(),session_id:z.string().uuid(),user_id:z.string().uuid().nullish(),cancelled_by:z.string().uuid().nullish(),status:z.string(),final_text:z.string(),error:z.string().nullish(),usage:z.object({input_tokens:z.number(),output_tokens:z.number(),cache_read_tokens:z.number().optional(),cache_write_tokens:z.number().optional()}),remote_job:z.unknown().optional(),created_at:z.string()});
export const pendingSchema = z.object({id:z.string(),session_id:z.string(),user_id:z.string(),message:z.string(),created_at:z.string()});
export const approvalSchema = z.object({id:z.string().uuid(),run_id:z.string().uuid(),tool_call:toolSchema,binding:z.unknown().optional(),status:z.string(),expires_at:z.string(),resolved_by:z.string().uuid().nullish()});
export type Approval = z.infer<typeof approvalSchema>;
/** Body of `POST …/approvals/{id}/resolve`; `note` (≤4000 chars) is returned to the agent, e.g. requested plan changes. */
export type ApprovalResolution = {approved:boolean;note?:string};
export const traceEventSchema = z.object({id:z.number().or(z.string()),kind:z.string(),data:z.unknown(),created_at:z.string()});
export type TraceEvent = z.infer<typeof traceEventSchema>;
export const traceSchema = z.array(traceEventSchema);
export const sessionReadSchema=z.object({session_id:z.string().uuid(),position:z.string().regex(/^\d+$/),head:z.string().regex(/^\d+$/),unread:z.string().regex(/^\d+$/)});
export const commandResult = z.object({events:z.array(z.unknown()).optional(),note:noteSchema.optional(),channel:channelSchema.optional(),board:boardSchema.optional(),message:messageSchema.optional()}).passthrough();
export function pretty(value: unknown) { return JSON.stringify(value, (key, v: unknown) => key === 'provider_data' ? undefined : v, 2); }
export function date(value?: string | null) { return value ? new Date(value).toLocaleString() : ''; }
