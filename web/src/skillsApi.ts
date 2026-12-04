import { z } from 'zod';
import { api, ApiError } from './transport';

export const skillNamePattern = /^[a-z0-9][a-z0-9-]{0,63}$/;
export const skillDescriptionLimit = 1024;
export const skillBodyLimit = 65536;

export const accountSkillSchema = z.object({ id: z.string().uuid(), name: z.string(), description: z.string(), body: z.string(), hidden: z.boolean(), created_at: z.string(), updated_at: z.string(), enabled_bot_ids: z.array(z.string().uuid()) });
export type AccountSkill = z.infer<typeof accountSkillSchema>;
export const accountSkillListSchema = z.array(accountSkillSchema);

export const botActiveSkillSchema = z.object({ skill_id: z.string().uuid(), name: z.string(), description: z.string(), body: z.string(), hidden: z.boolean(), owner_id: z.string().uuid(), owner_name: z.string() });
export const botOwnSkillSchema = z.object({ skill_id: z.string().uuid(), name: z.string(), description: z.string(), enabled: z.boolean() });
export const botSkillsSchema = z.object({ active: z.array(botActiveSkillSchema), mine: z.array(botOwnSkillSchema), can_disable_others: z.boolean(), can_enable: z.boolean() });
export type BotSkills = z.infer<typeof botSkillsSchema>;

export type SkillDraft = { name: string; description: string; body: string; hidden: boolean };

export const accountSkillsPath = '/api/v2/skills';
export const botSkillsPath = (botId: string) => `/api/v2/bots/${encodeURIComponent(botId)}/skills`;

export function createSkill(draft: SkillDraft) { return api(accountSkillsPath, 'POST', draft, undefined, accountSkillSchema); }
export function updateSkill(id: string, draft: SkillDraft, expectedUpdatedAt: string) { return api(`${accountSkillsPath}/${encodeURIComponent(id)}`, 'PATCH', { ...draft, expected_updated_at: expectedUpdatedAt }, undefined, accountSkillSchema); }
export async function deleteSkill(id: string) { await api(`${accountSkillsPath}/${encodeURIComponent(id)}`, 'DELETE'); }
export async function setBotSkill(botId: string, skillId: string, enabled: boolean) { await api(`${botSkillsPath(botId)}/${encodeURIComponent(skillId)}`, 'PUT', { enabled }); }

export function isConflict(reason: unknown) { return reason instanceof ApiError && reason.status === 409; }

/** Returns the first validation problem of a draft, or '' when it can be submitted. */
export function draftProblem(draft: SkillDraft) {
  if (!skillNamePattern.test(draft.name)) return 'Name must start with a lowercase letter or digit and use only lowercase letters, digits, and hyphens (max 64).';
  if (!draft.description.trim()) return 'Add a description so the agent knows when to load this skill.';
  if (draft.description.length > skillDescriptionLimit) return `Description must be at most ${skillDescriptionLimit} characters.`;
  if (!draft.body.trim()) return 'Write the skill instructions.';
  if (new TextEncoder().encode(draft.body).length > skillBodyLimit) return 'Instructions must be at most 64 KiB.';
  return '';
}
