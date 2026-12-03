import { useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { z } from 'zod';
import { api } from './transport';
import { botListSchema, botSchema, projectListSchema, projectSchema, secretGrantSchema, type Me } from './models';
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
  return <main className="workspace project-picker bot-picker">
    <div className="eyebrow">Welcome, {me.user.display_name}</div>
    <h1>Your bots</h1>
    <p>Each bot has one persistent agent conversation and its own projects.</p>
    <ErrorNotice message={bots.error || action.error} />
    <Loading loading={bots.loading} />
    <div className="bot-grid">{items.map(bot => <button className="bot-card" key={bot.id} disabled={action.busy} onClick={() => navigate(`/bots/${bot.id}/agent`, { state: location.state })}>
      <span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" />
      <strong>{bot.name}</strong><span>{bot.role} · Agent ready</span>
    </button>)}</div>
    {!bots.loading && !bots.error && items.length === 0 && <p className="notice">Create your first bot to start working without choosing a project first.</p>}
    <form onSubmit={event => { event.preventDefault(); void action.run(async () => { const bot = await api('/api/v2/bots', 'POST', { name: name.trim(), color }, undefined, z.object({ id: z.string().uuid() })); await refresh(); navigate(`/bots/${bot.id}/agent`); }); }}>
      <h2>Create a bot</h2>
      <label>Name<input required maxLength={100} value={name} onChange={event => setName(event.target.value)} placeholder="e.g. Release bot" /></label>
      <label>Color<input aria-label="Bot color" type="color" value={color} onChange={event => setColor(event.target.value)} /></label>
      <p className="muted">The bot’s agent context is created automatically. Projects can be added from its workspace.</p>
      <button className="primary" disabled={action.busy || !name.trim()}>Create bot</button>
    </form>
  </main>;
}

export function BotProjects({ bot }: { bot: z.infer<typeof botSchema> }) {
  const projects = useResource(`/api/v2/bots/${bot.id}/projects`, projectListSchema);
  const grant = useResource(`/api/v2/bots/${bot.id}/secrets/grant`, secretGrantSchema.nullable());
  const [name, setName] = useState('');
  const action = useAction();
  const navigate = useNavigate();
  const createProject = async () => {
    const project = await api(`/api/v2/bots/${bot.id}/projects`, 'POST', { name: name.trim() }, undefined, projectSchema);
    setName(''); await projects.refresh(); navigate(`/projects/${project.id}/agent`);
  };
  const setGrant = async (scope: 'metadata' | 'use') => { await api(`/api/v2/bots/${bot.id}/secrets/grant`, 'PUT', { scope }, undefined, secretGrantSchema); await grant.refresh(); };
  return <main className="workspace project-picker bot-projects">
    <div className="bot-heading"><span className="bot-swatch" style={{ backgroundColor: bot.color }} aria-hidden="true" /><div><div className="eyebrow">{bot.role} bot</div><h1>{bot.name} projects</h1></div></div>
    <p>Projects are execution workspaces owned by this bot. Agent Chat stays available in the sidebar.</p>
    <ErrorNotice message={projects.error || grant.error || action.error} />
    <Loading loading={projects.loading} />
    <div className="project-grid">{projects.data?.projects.map(project => <Link className="project-card" key={project.id} to={`/projects/${project.id}/agent`}><strong>{project.name}</strong><span>{project.role}</span></Link>)}</div>
    <form onSubmit={event => { event.preventDefault(); void action.run(createProject); }}><h2>Create a project</h2><label>Project name<input required maxLength={100} value={name} onChange={event => setName(event.target.value)} /></label><button className="primary" disabled={action.busy || !name.trim()}>Create project</button></form>
    <section className="settings-card"><h2>Secrets Store access</h2><p className="muted">Granting access lets this bot use secrets during approved tool execution. Secret values are never shown here or in chat.</p>{grant.data ? <><p>Current grant: <strong>{grant.data.scope}</strong>{grant.data.expires_at ? ` · expires ${new Date(grant.data.expires_at).toLocaleString()}` : ''}</p><button disabled={action.busy} onClick={() => void action.run(() => api(`/api/v2/bots/${bot.id}/secrets/grant`, 'DELETE', undefined, undefined, undefined).then(() => grant.refresh()))}>Revoke access</button></> : <div className="inline-actions"><button disabled={action.busy} onClick={() => void action.run(() => setGrant('metadata'))}>Grant metadata only</button><button className="primary" disabled={action.busy} onClick={() => void action.run(() => setGrant('use'))}>Grant secret use</button></div>}</section>
    <Link className="button" to="/secrets">Manage encrypted Secrets Store</Link>
  </main>;
}

export function BotUnavailable({ error }: { error: string }) { return <main className="workspace project-picker"><h1>Bot unavailable</h1><ErrorNotice message={error} /><Link className="button" to="/bots">Choose another bot</Link></main>; }

