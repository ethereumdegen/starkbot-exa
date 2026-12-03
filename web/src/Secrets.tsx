import { useState } from 'react';
import { api } from './transport';
import { secretListSchema, secretSchema } from './models';
import { ErrorNotice, Loading, useAction, useResource } from './state';

export function SecretsPage() {
  const secrets = useResource('/api/v2/secrets', secretListSchema);
  const [name, setName] = useState('');
  const [value, setValue] = useState('');
  const action = useAction();
  return <main className="workspace project-picker secrets-page">
    <div className="eyebrow">Private account storage</div><h1>Encrypted Secrets Store</h1>
    <p>Secret values are encrypted before storage and are never returned after creation. Grant bots access from their Projects page.</p>
    <ErrorNotice message={secrets.error || action.error} /><Loading loading={secrets.loading} />
    <div className="secret-list">{secrets.data?.map(secret => <article className="settings-card" key={secret.id}><strong>{secret.name}</strong><span className="muted">Updated {new Date(secret.updated_at).toLocaleString()}</span><button className="danger" disabled={action.busy} onClick={() => void action.run(async () => { await api(`/api/v2/secrets/${secret.id}`, 'DELETE'); await secrets.refresh(); })}>Revoke</button></article>)}</div>
    <form onSubmit={event => { event.preventDefault(); void action.run(async () => { await api('/api/v2/secrets', 'POST', { name: name.trim(), value }, undefined, secretSchema); setName(''); setValue(''); await secrets.refresh(); }); }}>
      <h2>Store a secret</h2><label>Name<input required maxLength={200} value={name} onChange={event => setName(event.target.value)} placeholder="e.g. NPM_TOKEN" /></label><label>Value<input required type="password" autoComplete="new-password" value={value} onChange={event => setValue(event.target.value)} /></label><button className="primary" disabled={action.busy || !name.trim() || !value}>Encrypt and store</button>
    </form>
  </main>;
}
