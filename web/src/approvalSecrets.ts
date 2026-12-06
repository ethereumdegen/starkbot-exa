import { z } from 'zod';

/** `binding.secrets[]` of a shell approval: the Secrets Store entries it injects, with each entry's owner
 *  (`null` once the secret no longer resolves). Only a secret's owner can approve or deny its use. */
const bindingSchema = z.object({secrets: z.array(z.object({
  name: z.string(),
  owner: z.object({user_id: z.string(), name: z.string().nullish(), email: z.string().nullish()}).nullish(),
}).passthrough()).optional()}).passthrough();

export type ApprovalSecret = {name: string; owner: string | null; ownerId: string | null};

export function approvalSecrets(binding: unknown): ApprovalSecret[] {
  const parsed = bindingSchema.safeParse(binding);
  if (!parsed.success) return [];
  return (parsed.data.secrets || []).map(secret => ({name: secret.name, ownerId: secret.owner?.user_id ?? null, owner: secret.owner ? secret.owner.name || secret.owner.email || 'its owner' : null}));
}

/** The secrets `userId` can't approve: owned by someone else (or by nobody any more). */
export function secretsAwaitingOthers(binding: unknown, userId: string): ApprovalSecret[] {
  return approvalSecrets(binding).filter(secret => secret.ownerId !== userId);
}

/** "Waiting for Ada to approve use of DEPLOY_KEY" (one sentence per owner). */
export function waitingText(secrets: ApprovalSecret[]): string {
  const byOwner = new Map<string, string[]>();
  for (const secret of secrets) { const owner = secret.owner || "the secret's owner"; byOwner.set(owner, [...(byOwner.get(owner) || []), secret.name]); }
  return [...byOwner].map(([owner, names]) => `Waiting for ${owner} to approve use of ${names.join(', ')}.`).join(' ');
}
