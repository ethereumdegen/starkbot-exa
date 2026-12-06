import type { ModelCatalog } from './models';

type Provider = ModelCatalog['providers'][number];

/** Why a session on `provider` can't start a turn, and (before its first run) a usable provider to switch to. */
export type ProviderIssue = {reason: string; switchTo?: {id: string; name: string; model: string}};

/** A provider that can start turns: connected and offering at least one model. */
export function usableProvider(provider: Provider): boolean {
  return provider.configured && provider.models.length > 0;
}

/** `null` while the catalog loads or when `provider` is usable. A provider missing from the
 *  catalog counts as unconfigured (for example a disconnected ChatGPT plan). */
export function providerIssue(catalog: ModelCatalog | undefined, provider: string, locked: boolean): ProviderIssue | null {
  if (!catalog || !provider) return null;
  const entry = catalog.providers.find(item => item.id === provider);
  if (entry && usableProvider(entry)) return null;
  const name = entry?.name || (provider === 'chatgpt' ? 'ChatGPT plan' : provider);
  const reason = entry?.notice || (!entry || !entry.configured
    ? provider === 'chatgpt' ? 'The ChatGPT plan is not connected.' : `${name} API key is not connected.`
    : `${name} offers no models to this app.`);
  const candidates = catalog.providers.filter(item => item.id !== provider && usableProvider(item));
  const target = candidates.find(item => item.id === catalog.default_provider) || candidates[0];
  if (locked || !target) return {reason};
  const model = target.id === catalog.default_provider && target.models.some(item => item.id === catalog.default_model) ? catalog.default_model : target.models[0].id;
  return {reason, switchTo: {id: target.id, name: target.name, model}};
}
