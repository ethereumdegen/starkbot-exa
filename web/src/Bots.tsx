import { useEffect, useId, useState, type CSSProperties } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { z } from 'zod';
import { api, INSTANCE, native } from './transport';
import { botListSchema, botSchema, integrationSchema, botWorkspaceSchema, leaseReleaseSchema, secretGrantSchema, type BotWorkspace } from './models';
import { API, ErrorNotice, instanceEvents, Loading, useAction, useBotScope, useResource, useWorkspace } from './state';
import './Bots.css';

const integrationListSchema = z.array(integrationSchema);

export function BotPicker() {
  const { canWrite, admin } = useWorkspace();
  const bots = useResource(`${API}/bots`, botListSchema, 'instance', INSTANCE, undefined, instanceEvents.bots);
  const integrations = useResource(admin ? `${API}/integrations` : null, integrationListSchema, 'instance', INSTANCE, undefined, instanceEvents.integrations);
  const modelMissing = !!integrations.data && !integrations.data.some(item => item.kind === 'openai' || item.kind === 'anthropic' || (item.kind === 'chatgpt' && item.metadata.status === 'connected'));
  const [name, setName] = useState('');
  const [color, setColor] = useState('#7c9cff');
  const action = useAction();
  const navigate = useNavigate();
  const location = useLocation();
  const items = bots.data?.bots || [];
  const createBot = async () => {
    const bot = await api(`${API}/bots`, 'POST', { name: name.trim(), color }, undefined, z.object({ id: z.string().uuid() }));
    navigate(`/bots/${bot.id}/agent`);
  };
  return <main className="workspace page bot-picker bot-home">
    <header className="bot-home-header">
      <div><div className="eyebrow">Workspace</div><h1>Bots</h1><p>Every bot is shared by the whole team: each has one persistent agent and its own shared Buildr workspace.</p></div>
      <div className="bot-count"><strong>{items.length}</strong><span>{items.length === 1 ? 'bot' : 'bots'}</span></div>
    </header>
    <ErrorNotice message={bots.error || action.error} />
    {modelMissing && <section className="notice" role="note"><strong>No model provider is connected yet.</strong> Continue with ChatGPT or connect a model provider key, and Buildr, in <Link to="/admin/connections">Admin → Connections</Link> so bots can answer and run tools.</section>}
    <Loading loading={bots.loading} />
    {!bots.loading && !bots.error && items.length === 0 && <section className="bot-empty"><div className="bot-empty-mark">✦</div><div><h2>{canWrite ? 'Start with your first bot' : 'No bots yet'}</h2><p>{canWrite ? 'Name it for the kind of work it does. Its agent context is created automatically.' : 'A member or admin can create the first bot.'}</p></div></section>}
    {!!items.length && <section className="bot-section"><div className="section-heading"><div><h2>All bots</h2><p className="muted">Open one to continue its agent conversation.</p></div></div><div className="bot-grid">{items.map(bot => <button className="bot-card" key={bot.id} disabled={action.busy} onClick={() => navigate(`/bots/${bot.id}/agent`, { state: location.state })}>
      <span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" /><span className="bot-card-copy"><strong>{bot.name}</strong><small>Agent ready</small></span><span className="bot-card-arrow" aria-hidden="true">→</span>
    </button>)}</div></section>}
    {canWrite && !native && <form className="bot-create-card" onSubmit={event => { event.preventDefault(); void action.run(createBot); }}>
      <div><div className="eyebrow">New bot</div><h2>Create a bot</h2><p className="muted">Give it a name and color. Everyone in the workspace can use it.</p></div>
      <div className="bot-create-fields"><label>Name<input required maxLength={100} value={name} onChange={event => setName(event.target.value)} placeholder="e.g. Release bot" /></label><BotColorField value={color} onChange={setColor} /></div>
      <button className="primary" disabled={action.busy || !name.trim()}>Create bot <span aria-hidden="true">→</span></button>
    </form>}
  </main>;
}

/** Picks the bot whose Agent Chat an action outside a bot (a chat message, a task) uses; selects the first bot until one is chosen. */
export function BotSelect({ value, onChange, label = 'Bot' }: { value: string; onChange: (botId: string) => void; label?: string }) {
  const bots = useResource(`${API}/bots`, botListSchema, 'instance', INSTANCE, undefined, instanceEvents.bots);
  const first = bots.data?.bots[0]?.id;
  useEffect(() => { if (!value && first) onChange(first); }, [value, first]);
  return <label>{label}<select required value={value} onChange={event => onChange(event.target.value)}>
    {!bots.data?.bots.length && <option value="">{bots.loading ? 'Loading bots…' : 'No bots yet'}</option>}
    {bots.data?.bots.map(bot => <option key={bot.id} value={bot.id}>{bot.name}</option>)}
  </select><ErrorNotice message={bots.error} /></label>;
}

/** Bot name and color; an admin or the bot's creator (while a member) may change them (the server decides). */
export function BotSettings({ refresh }: { refresh: () => Promise<void> }) {
  const { bot, base, manage: authority } = useBotScope();
  // Renaming a bot needs a browser session; desktop API keys are refused, so the form is read-only there.
  const manage = authority && !native;
  const [name, setName] = useState(bot.name);
  const [color, setColor] = useState(bot.color);
  const [saved, setSaved] = useState(false);
  const action = useAction();
  const changed = name.trim() !== bot.name || color.toLowerCase() !== bot.color.toLowerCase();
  const save = async () => {
    setSaved(false);
    await api(base, 'PATCH', { name: name.trim(), color }, undefined, botSchema);
    await refresh();
    setSaved(true);
  };
  return <main className="workspace page bot-settings">
    <header className="bot-page-header"><div className="bot-identity"><span className="bot-swatch" style={{ backgroundColor: color }} aria-hidden="true" /><div><div className="eyebrow">Bot settings</div><h1>{bot.name}</h1></div></div></header>
    <ErrorNotice message={action.error} />
    <form className="bot-create-card" onSubmit={event => { event.preventDefault(); void action.run(save); }}>
      <div><h2>Name and color</h2><p className="muted">Shown in the bot list, the navigation and this bot's pages. Admins and the bot's creator can change them{native ? ' in a browser signed in to this workspace' : ''}.</p></div>
      <div className="bot-create-fields"><label>Name<input required maxLength={100} value={name} disabled={!manage} onChange={event => { setName(event.target.value); setSaved(false); }} /></label><BotColorField value={color} disabled={!manage} onChange={value => { setColor(value); setSaved(false); }} /></div>
      {manage && <button className="primary" disabled={action.busy || !name.trim() || !changed}>Save changes</button>}
      {saved && <p role="status" className="muted">Saved.</p>}
    </form>
  </main>;
}

const botColors = [
  ['Periwinkle', '#7c9cff'], ['Sky', '#4fb3f0'], ['Teal', '#3cc5b8'], ['Green', '#5cc77a'], ['Yellow', '#f0c34e'],
  ['Orange', '#f39a4d'], ['Red', '#ee6b6b'], ['Pink', '#e877b5'], ['Violet', '#a98bf7'],
] as const;

/** Preset swatches plus a custom swatch backed by the native color input. */
function BotColorField({ value, disabled, onChange }: { value: string; disabled?: boolean; onChange: (color: string) => void }) {
  const group = useId();
  const current = value.toLowerCase();
  const custom = !botColors.some(([, color]) => color === current);
  return <fieldset className="bot-color-field" disabled={disabled}>
    <legend>Color <span className="bot-color-value">{value.toUpperCase()}</span></legend>
    <div className="bot-color-options">
      {botColors.map(([label, color]) => <label key={color} className="bot-color-option" title={label} style={{ '--option': color } as CSSProperties}>
        <input type="radio" name={group} value={color} aria-label={label} checked={current === color} onChange={() => onChange(color)} />
      </label>)}
      <label className={`bot-color-option bot-color-custom${custom ? ' selected' : ''}`} title="Custom color" style={{ '--option': value } as CSSProperties}>
        <input type="color" aria-label="Custom color" value={value} onChange={event => onChange(event.target.value)} />
      </label>
    </div>
  </fieldset>;
}

/** Bot landing page: its shared Buildr workspace and Secrets Store access. */
export function BotOverview() {
  const { bot, base, manage } = useBotScope();
  const grant = useResource(native ? null : `${base}/secrets/grant`, secretGrantSchema.nullable());
  const workspace = useResource(`${base}/workspace`, botWorkspaceSchema, 'bot', bot.id);
  const action = useAction();
  const [released, setReleased] = useState('');
  const setGrant = async (scope: 'metadata' | 'use') => { await api(`${base}/secrets/grant`, 'PUT', { scope }, undefined, secretGrantSchema); await grant.refresh(); };
  const release = (checkout: BotWorkspace['checkouts'][number]) => {
    if (!checkout.lease_session_id) return;
    const holder = checkout.lease_session_title || checkout.lease_session_id;
    if (!confirm(`Release the lease of ${checkout.repo || checkout.dir} held by session “${holder}”?\n\nThat session's run is cancelled and its unresolved operations are recorded as abandoned by you. Files are not touched: if the tree has uncommitted changes they stay, and the next session that changes this checkout asks for approval to adopt them.`)) return;
    setReleased('');
    void action.run(async () => {
      const result = await api(`${base}/workspace/release-lease`, 'POST', { dir: checkout.dir, session_id: checkout.lease_session_id }, undefined, leaseReleaseSchema);
      setReleased(result.message);
      await workspace.refresh();
    });
  };
  return <main className="workspace page bot-overview">
    <header className="bot-page-header"><Link className="bot-back-link" to="/bots">← All bots</Link><div className="bot-identity"><span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" /><div><div className="eyebrow">Bot</div><h1>{bot.name}</h1></div></div><Link className="button primary" to={`/bots/${bot.id}/agent`}>Open Agent Chat <span aria-hidden="true">→</span></Link></header>
    <ErrorNotice message={grant.error || workspace.error || action.error} />
    <BotWorkspaceCard workspace={workspace.data} loading={workspace.loading} botId={bot.id} busy={action.busy} release={release} released={released} />
    {!native && <section className="bot-access-card"><div><div className="eyebrow">Credentials</div><h2>Secrets Store access</h2><p className="muted">Granted secrets can be injected as environment variables into commands you approve; the bot never sees their values. With metadata only, the bot sees the names but cannot use them. {!manage && 'Only an admin or the bot\'s creator can grant a bot access.'}</p></div>{grant.data ? <div className="access-status"><span className="badge">Access: {grant.data.scope}</span>{grant.data.expires_at && <small>Expires {new Date(grant.data.expires_at).toLocaleString()}</small>}{manage && <button disabled={action.busy} onClick={() => void action.run(() => api(`${base}/secrets/grant`, 'DELETE').then(() => grant.refresh()))}>Revoke access</button>}</div> : manage ? <div className="inline-actions"><button disabled={action.busy} onClick={() => void action.run(() => setGrant('metadata'))}>Metadata only</button><button className="primary" disabled={action.busy} onClick={() => void action.run(() => setGrant('use'))}>Allow secret use</button></div> : <span className="badge">No access</span>}<Link className="button" to="/secrets">Manage Secrets Store <span aria-hidden="true">→</span></Link></section>}
  </main>;
}

/** How a lease holder is doing: `unreconciled` sessions are paused on operations whose outcome was never confirmed. */
const holderStates: Record<string, string> = { active: 'active', idle: 'idle', unreconciled: 'awaiting Resolve on its run' };

/** The bot's persistent Buildr workspace: status, checkouts and which session holds each lease. The bot's owner and
 *  its admins can force-release a stuck holder's lease (Release lease). */
function BotWorkspaceCard({ workspace, loading, botId, busy, release, released }: { workspace?: BotWorkspace | null; loading: boolean; botId: string; busy: boolean; release: (checkout: BotWorkspace['checkouts'][number]) => void; released: string }) {
  return <section className="bot-access-card bot-workspace-card"><div><div className="eyebrow">Agent Chat</div><h2>Workspace</h2><p className="muted">One persistent Buildr workspace shared by all of this bot's Agent Chat sessions. Any session reads its checkouts; changing one takes its working-tree lease, which moves on once the holder's changes are committed. Leases are Starkbot's: a session stuck holding one is unblocked on its own run (Resolve) or here by the bot's owner or an admin (Release lease).</p></div>
    {released && <p role="status" className="muted">{released}</p>}
    {loading ? <p className="muted">Loading…</p> : !workspace ? <p className="muted">None yet — the first Agent Chat session that needs one provisions it.</p> : <dl className="bot-workspace-details">
      <dt>Workspace</dt><dd><code>{workspace.workspace_id}</code> · {workspace.status || 'status unavailable'}{workspace.status_error && <small> ({workspace.status_error})</small>}{!workspace.current_connection && <small> · not reused by the current Buildr connection</small>}</dd>
      <dt>Attached sessions</dt><dd>{workspace.sessions.length ? workspace.sessions.map(item => item.title).join(', ') : 'None'}</dd>
      <dt>Checkouts</dt><dd>{workspace.checkouts.length ? <ul className="bot-workspace-checkouts">{workspace.checkouts.map(item => <li key={item.dir}><CheckoutSource repo={item.repo} dir={item.dir} /> · {item.lease_session_id ? <>lease: <Link to={`/bots/${botId}/agent/${item.lease_session_id}`}>{item.lease_session_title || item.lease_session_id}</Link>{item.lease && <small> ({holderStates[item.lease.holder] || item.lease.holder})</small>}{workspace.can_release_leases && <> <button className="bot-release-lease" disabled={busy} onClick={() => release(item)}>Release lease</button></>}</> : 'lease free'}{!!item.branches.length && <> · {item.branches.length} session branch{item.branches.length === 1 ? '' : 'es'}</>}</li>)}</ul> : 'None yet — the agent clones repositories on demand'}</dd>
    </dl>}
  </section>;
}

/** A workspace checkout's source; a `null` repo is the workspace's `app` directory, not yet published. */
export function CheckoutSource({ repo, dir }: { repo: string | null; dir: string }) {
  return repo ? <><code>{repo}</code> in <code>{dir}</code></> : <><code>{dir}</code> (not published)</>;
}

export function BotUnavailable({ error }: { error: string }) { return <main className="workspace page"><h1>Bot unavailable</h1><ErrorNotice message={error} /><Link className="button" to="/bots">Choose another bot</Link></main>; }
