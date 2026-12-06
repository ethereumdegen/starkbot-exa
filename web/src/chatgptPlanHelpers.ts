import { z } from 'zod';

/** ChatGPT settings → Usage: where plan usage and starkbot's limits are reviewed. */
export const MANAGE_USAGE_URL = 'https://chatgpt.com/settings/usage';
/** The loopback address OpenAI redirects to after approval; nothing listens there. */
export const CALLBACK_PREFIX = 'http://127.0.0.1:1455/auth/callback';
export const PASTE_INSTRUCTIONS = "After you approve, your browser shows a page that can't be reached at 127.0.0.1. That's expected: copy the full address from the address bar and paste it here.";

/** `POST /api/v3/integrations/chatgpt/start`. */
export const chatgptStartSchema = z.object({authorize_url:z.string().url(),redirect_uri:z.string(),expires_at:z.string(),registration:z.enum(['new','saved'])});
/** The non-secret metadata of a `chatgpt` connection (tokens never leave the server). */
export const chatgptMetadataSchema = z.object({status:z.string().optional(),status_reason:z.string().nullish(),email:z.string().nullish(),name:z.string().nullish(),client_id:z.string().nullish(),connected_at:z.string().nullish(),refreshed_at:z.string().nullish(),models:z.array(z.object({id:z.string(),name:z.string()})).default([])}).passthrough();
export type ChatgptMetadata = z.infer<typeof chatgptMetadataSchema>;

/** Whether pasted text is shaped like the callback address (the server checks it fully). */
export function looksLikeCallback(text: string): boolean {
  try {
    const url = new URL(text.trim());
    return url.protocol === 'http:' && url.host === '127.0.0.1:1455' && url.pathname === '/auth/callback' && url.searchParams.has('state');
  } catch {
    return false;
  }
}

/** Run errors from ChatGPT plan usage limits name the Manage usage page. */
export function mentionsManageUsage(error?: string | null): boolean {
  return !!error && error.includes(MANAGE_USAGE_URL);
}

export function chatgptMetadata(metadata: unknown): ChatgptMetadata {
  const parsed = chatgptMetadataSchema.safeParse(metadata ?? {});
  return parsed.success ? parsed.data : {models: []};
}
