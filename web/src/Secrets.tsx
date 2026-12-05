import { useState } from 'react';
import { api, native } from './transport';
import { secretListSchema, secretSchema } from './models';
import { API, ErrorNotice, Loading, useAction, useResource } from './state';
import './Secrets.css';

export function SecretsPage() {
  const secrets = useResource(native ? null : `${API}/secrets`, secretListSchema);
  const [kind, setKind] = useState<'openai'|'openrouter'|'custom'>('openai');
  const [name, setName] = useState('OPENAI_API_KEY');
  const [value, setValue] = useState('');
  const action = useAction();
  const chooseKind = (next: 'openai'|'openrouter'|'custom') => { setKind(next); setName(next === 'openai' ? 'OPENAI_API_KEY' : next === 'openrouter' ? 'OPENROUTER_API_KEY' : ''); };
  if (native) return <main className="workspace page secrets-page"><h1>Secrets Store</h1><p className="notice">Manage your Secrets Store in a browser signed in to this workspace. API keys cannot read or change secrets.</p></main>;
  return <main className="workspace page secrets-page">
    <header className="secrets-header"><div><div className="eyebrow">Private account storage</div><h1>Secrets Store</h1><p>Save provider keys once, then grant individual bots access when they need them.</p></div><div className="secret-lock-mark" aria-hidden="true">⌁</div></header>
    <ErrorNotice message={secrets.error || action.error} /><Loading loading={secrets.loading} />
    <div className="secrets-layout">
      <section className="secret-list"><div className="section-heading"><div><h2>Saved credentials</h2><p className="muted">Values are encrypted and never displayed again.</p></div></div>{secrets.data?.map(secret => <article className="secret-card" key={secret.id}><div className="secret-card-icon" aria-hidden="true">•••</div><div><strong>{secret.name}</strong><span className="muted">Updated {new Date(secret.updated_at).toLocaleString()}</span></div><button className="danger" disabled={action.busy} onClick={() => void action.run(async () => { await api(`${API}/secrets/${secret.id}`, 'DELETE'); await secrets.refresh(); })}>Revoke</button></article>)}{!secrets.loading&&!secrets.error&&!secrets.data?.length&&<div className="inline-empty"><strong>No credentials yet.</strong><span>Add an OpenAI or OpenRouter key to get started.</span></div>}</section>
      <form className="secret-create-card" onSubmit={event => { event.preventDefault(); void action.run(async () => { await api(`${API}/secrets`, 'POST', { name: name.trim(), value }, undefined, secretSchema); setValue(''); await secrets.refresh(); }); }}>
        <div><div className="eyebrow">Add credential</div><h2>Store a provider key</h2><p className="muted">The value is write-only. You will not be able to reveal it later.</p></div>
        <fieldset disabled={action.busy}><legend>What are you adding?</legend><div className="secret-kind-grid"><button type="button" className={kind==='openai'?'selected':''} onClick={() => chooseKind('openai')}><strong>OpenAI</strong><span>OPENAI_API_KEY</span></button><button type="button" className={kind==='openrouter'?'selected':''} onClick={() => chooseKind('openrouter')}><strong>OpenRouter</strong><span>OPENROUTER_API_KEY</span></button><button type="button" className={kind==='custom'?'selected':''} onClick={() => chooseKind('custom')}><strong>Custom</strong><span>Any secret name</span></button></div></fieldset>
        <label>Secret name<input required maxLength={200} value={name} onChange={event => setName(event.target.value)} /></label><label>{kind==='custom'?'Secret value':'API key'}<input required type="password" autoComplete="new-password" spellCheck={false} value={value} onChange={event => setValue(event.target.value)} placeholder={kind==='openrouter'?'sk-or-v1-…':'sk-…'} /></label><button className="primary" disabled={action.busy || !name.trim() || !value}>Encrypt and store <span aria-hidden="true">→</span></button>
      </form>
    </div>
  </main>;
}
