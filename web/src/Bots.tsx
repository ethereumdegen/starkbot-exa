import { useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { z } from 'zod';
import { api } from './transport';
import { botListSchema, botSchema, botWorkspaceSchema, projectListSchema, projectSchema, secretGrantSchema, type BotWorkspace, type Me } from './models';
import { ErrorNotice, Loading, useAction, useResource } from './state';
import './Bots.css';

export function BotPicker({ me, refresh }: { me: Me; refresh: () => Promise<void> }) {
  const bots = useResource('/api/v2/bots', botListSchema);
  const [name, setName] = useState('');
  const [color, setColor] = useState('#7c9cff');
  const action = useAction();
  const navigate = useNavigate();
  const location = useLocation();
  const items = bots.data?.bots || me.bots;
  const createBot = async () => {
    const bot = await api('/api/v2/bots', 'POST', { name: name.trim(), color }, undefined, z.object({ id: z.string().uuid() }));
    await refresh();
    navigate(`/bots/${bot.id}/agent`);
  };
  return <main className="workspace project-picker bot-picker bot-home">
    <header className="bot-home-header">
      <div><div className="eyebrow">Workspace</div><h1>Your bots</h1><p>Focused workspaces with one persistent agent and as many projects as you need.</p></div>
      <div className="bot-count"><strong>{items.length}</strong><span>{items.length === 1 ? 'bot' : 'bots'}</span></div>
    </header>
    <ErrorNotice message={bots.error || action.error} />
    <Loading loading={bots.loading} />
    {!bots.loading && !bots.error && items.length === 0 && <section className="bot-empty"><div className="bot-empty-mark">✦</div><div><h2>Start with your first bot</h2><p>Name it for the kind of work it does. Its agent context is created automatically.</p></div></section>}
    {!!items.length && <section className="bot-section"><div className="section-heading"><div><h2>All bots</h2><p className="muted">Open one to continue its agent conversation.</p></div></div><div className="bot-grid">{items.map(bot => <button className="bot-card" key={bot.id} disabled={action.busy} onClick={() => navigate(`/bots/${bot.id}/agent`, { state: location.state })}>
      <span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" /><span className="bot-card-copy"><strong>{bot.name}</strong><small>{bot.role} · Agent ready</small></span><span className="bot-card-arrow" aria-hidden="true">→</span>
    </button>)}</div></section>}
    <form className="bot-create-card" onSubmit={event => { event.preventDefault(); void action.run(createBot); }}>
      <div><div className="eyebrow">New workspace</div><h2>Create a bot</h2><p className="muted">Give it a name and color. You can add projects and credentials afterward.</p></div>
      <div className="form-row bot-create-fields"><label>Name<input required maxLength={100} value={name} onChange={event => setName(event.target.value)} placeholder="e.g. Release bot" /></label><label className="color-field">Color<input aria-label="Bot color" type="color" value={color} onChange={event => setColor(event.target.value)} /></label></div>
      <button className="primary" disabled={action.busy || !name.trim()}>Create bot <span aria-hidden="true">→</span></button>
    </form>
  </main>;
}

export function BotProjects({ bot }: { bot: z.infer<typeof botSchema> }) {
  const projects = useResource(`/api/v2/bots/${bot.id}/projects`, projectListSchema);
  const grant = useResource(`/api/v2/bots/${bot.id}/secrets/grant`, secretGrantSchema.nullable());
  const workspace = useResource(`/api/v2/projects/${bot.agent_project_id}/bot-workspace`, botWorkspaceSchema);
  const [name, setName] = useState('');
  const action = useAction();
  const navigate = useNavigate();
  const createProject = async () => {
    const project = await api(`/api/v2/bots/${bot.id}/projects`, 'POST', { name: name.trim() }, undefined, projectSchema);
    setName('');
    await projects.refresh();
    navigate(`/projects/${project.id}/agent`);
  };
  const setGrant = async (scope: 'metadata' | 'use') => { await api(`/api/v2/bots/${bot.id}/secrets/grant`, 'PUT', { scope }, undefined, secretGrantSchema); await grant.refresh(); };
  return <main className="workspace project-picker bot-projects">
    <header className="bot-page-header"><Link className="bot-back-link" to="/bots">← All bots</Link><div className="bot-identity"><span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" /><div><div className="eyebrow">{bot.role} bot</div><h1>{bot.name}</h1></div></div><Link className="button primary" to={`/bots/${bot.id}/agent`}>Open Agent Chat <span aria-hidden="true">→</span></Link></header>
    <p className="bot-page-intro">Projects are where this bot does focused work. The Agent Chat above stays shared across all of them.</p>
    <ErrorNotice message={projects.error || grant.error || workspace.error || action.error} />
    <Loading loading={projects.loading} />
    <section className="project-section"><div className="section-heading"><div><h2>Projects</h2><p className="muted">{projects.data?.projects.length || 0} project{projects.data?.projects.length === 1 ? '' : 's'}</p></div><form className="quick-create" onSubmit={event => { event.preventDefault(); void action.run(createProject); }}><label className="sr-only" htmlFor="new-project-name">Project name</label><input id="new-project-name" required maxLength={100} value={name} onChange={event => setName(event.target.value)} placeholder="New project name" /><button className="primary" disabled={action.busy || !name.trim()}>Add project</button></form></div>
      {!!projects.data?.projects.length && <div className="project-grid">{projects.data.projects.map(project => <Link className="project-card" key={project.id} to={`/projects/${project.id}/agent`}><strong>{project.name}</strong><span>{project.repo || 'Empty workspace'} <span aria-hidden="true">→</span></span></Link>)}</div>}
      {!projects.loading && !projects.error && !projects.data?.projects.length && <div className="inline-empty"><strong>No projects yet.</strong><span>Add one when this bot needs a dedicated workspace.</span></div>}
    </section>
    <BotWorkspaceCard workspace={workspace.data} loading={workspace.loading} />
    <section className="bot-access-card"><div><div className="eyebrow">Credentials</div><h2>Secrets Store access</h2><p className="muted">Allow this bot to use encrypted credentials during approved tool execution. Values are never shown in chat.</p></div>{grant.data ? <div className="access-status"><span className="badge">Access: {grant.data.scope}</span>{grant.data.expires_at && <small>Expires {new Date(grant.data.expires_at).toLocaleString()}</small>}<button disabled={action.busy} onClick={() => void action.run(() => api(`/api/v2/bots/${bot.id}/secrets/grant`, 'DELETE', undefined, undefined, undefined).then(() => grant.refresh()))}>Revoke access</button></div> : <div className="inline-actions"><button disabled={action.busy} onClick={() => void action.run(() => setGrant('metadata'))}>Metadata only</button><button className="primary" disabled={action.busy} onClick={() => void action.run(() => setGrant('use'))}>Allow secret use</button></div>}<Link className="button" to="/secrets">Manage Secrets Store <span aria-hidden="true">→</span></Link></section>
  </main>;
}

/** The bot's persistent Buildr workspace: status, checkouts and which session holds each lease. */
function BotWorkspaceCard({ workspace, loading }: { workspace?: BotWorkspace | null; loading: boolean }) {
  return <section className="bot-access-card bot-workspace-card"><div><div className="eyebrow">Agent Chat</div><h2>Workspace</h2><p className="muted">One persistent Buildr workspace shared by all of this bot's Agent Chat sessions. Any session reads its checkouts; changing one takes its working-tree lease, which moves on once the holder's changes are committed.</p></div>
    {loading ? <p className="muted">Loading…</p> : !workspace ? <p className="muted">None yet — the first Agent Chat session that needs one provisions it.</p> : <dl className="bot-workspace-details">
      <dt>Workspace</dt><dd><code>{workspace.workspace_id}</code> · {workspace.status || 'status unavailable'}{workspace.status_error && <small> ({workspace.status_error})</small>}{!workspace.current_connection && <small> · not reused by the current Buildr connection</small>}</dd>
      <dt>Attached sessions</dt><dd>{workspace.sessions.length ? workspace.sessions.map(item => item.title).join(', ') : 'None'}</dd>
      <dt>Checkouts</dt><dd>{workspace.checkouts.length ? <ul className="bot-workspace-checkouts">{workspace.checkouts.map(item => <li key={item.dir}><code>{item.repo}</code> in <code>{item.dir}</code> · {item.lease_session_id ? <>lease: {item.lease_session_title || item.lease_session_id}</> : 'lease free'}{!!item.branches.length && <> · {item.branches.length} session branch{item.branches.length === 1 ? '' : 'es'}</>}</li>)}</ul> : 'None yet — the agent clones repositories on demand'}</dd>
    </dl>}
  </section>;
}

export function BotUnavailable({ error }: { error: string }) { return <main className="workspace project-picker"><h1>Bot unavailable</h1><ErrorNotice message={error} /><Link className="button" to="/bots">Choose another bot</Link></main>; }

