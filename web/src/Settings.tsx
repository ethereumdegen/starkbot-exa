import { useEffect, useState } from 'react';
import { Link, Navigate, NavLink, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, INSTANCE, api, native, serverOrigin } from './transport';
import { date, integrationSchema, memberSchema, policySchema, roleSchema, type Integration, type Member } from './models';
import { ChatGPTPlanCard } from './ChatGPTPlan';
import { API, ErrorNotice, instanceEvents, Loading, SecondarySidebar, useAction, useBotScope, useResource, useWorkspace } from './state';
const membersSchema=z.array(memberSchema);
const integrationsSchema=z.array(integrationSchema);
const invitationsSchema=z.array(z.object({id:z.string().uuid(),email:z.string(),role:roleSchema,created_at:z.string(),expires_at:z.string(),accepted_at:z.string().nullish(),revoked_at:z.string().nullish()}));
const invitationSchema=z.object({id:z.string().uuid(),email:z.string(),role:roleSchema,expires_at:z.string(),sign_in_url:z.string()});
const keysSchema=z.array(z.object({id:z.string(),name:z.string(),scope:z.string(),user_id:z.string().uuid(),email:z.string(),created_at:z.string(),expires_at:z.string().nullish(),revoked_at:z.string().nullish()}));
const browserSessionsSchema=z.array(z.object({id:z.string(),created_at:z.string(),expires_at:z.string(),revoked_at:z.string().nullish(),current:z.boolean()}));
const usageSchema=z.object({period_start:z.string(),input_tokens:z.number(),output_tokens:z.number(),cache_read_tokens:z.number(),cache_write_tokens:z.number(),total_tokens:z.number(),monthly_token_limit:z.number().nullish(),limit_reached:z.boolean()});
const settingsSchema=z.object({budget:z.object({monthly_token_limit:z.number().nullish()}),policy:policySchema});
const roles=['viewer','member','admin'] as const;
const adminSections=[['members','Members & invitations'],['connections','Connections'],['usage','Budget, policy & usage'],['backup','Backup']] as const;

/** Instance administration (admins only): the team, provider and Buildr connections, budget and policy, backups. */
export function AdminPage() {
  const {section}=useParams();
  if(!section)return <Navigate to="/admin/members" replace/>;
  return <main className="workspace split"><SecondarySidebar label="Admin"><h2>Admin</h2>
    {adminSections.map(([path,label])=><NavLink className="resource-link" key={path} to={`/admin/${path}`}>{label}</NavLink>)}
    </SecondarySidebar><section className="main-panel settings-page">{section==='members'?<Members/>:section==='connections'?<><h1>Connections</h1><Integrations/></>:section==='usage'?<Usage/>:section==='backup'?<Backup/>:<h1>Admin section not found</h1>}</section></main>;
}
function Members() {
  const {me,refreshAuthority}=useWorkspace();const members=useResource(`${API}/members`,membersSchema,'instance',INSTANCE,undefined,instanceEvents.members);
  const action=useAction();
  // The server keeps one enabled admin; say so plainly instead of echoing the raw conflict.
  const update=(member:Member,change:{role?:string;disabled?:boolean},question:string)=>{if(!confirm(question))return;void action.run(async()=>{try{await api(`${API}/members/${member.id}`,'PATCH',change,undefined,memberSchema);}catch(reason){if(reason instanceof ApiError&&reason.status===409&&reason.message.includes('retain an enabled admin'))throw new Error('This is the last enabled admin. Make another member an admin before demoting or disabling this one.');throw reason;}await Promise.all([members.refresh(),member.id===me.user.id?refreshAuthority():undefined]);});};
  return <><h1>Members & invitations</h1><p className="muted">Everyone here shares every bot, Agent Chat session, chat channel and task board. Roles apply to the whole workspace: viewers read, members contribute, admins also manage the team, connections and policy.</p>
    <ErrorNotice message={action.error||members.error}/><Loading loading={members.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Person</th><th>Role</th><th>Status</th>{!native&&<th>Actions</th>}</tr></thead><tbody>{members.data?.map(member=><tr key={member.id}>
      <td><strong>{member.display_name||member.email}</strong><small>{member.email}{member.id===me.user.id?' · you':''}</small></td>
      <td>{native?member.role:<select aria-label={`Role for ${member.display_name||member.email}`} value={member.role} disabled={action.busy||!!member.disabled_at} onChange={e=>update(member,{role:e.target.value},`Change ${member.email}'s role to ${e.target.value}? Their API keys are revoked.`)}>{roles.map(item=><option key={item}>{item}</option>)}</select>}</td>
      <td>{member.disabled_at?<>Disabled<small>since {date(member.disabled_at)}</small></>:<>Active<small>{member.last_sign_in_at?`last sign-in ${date(member.last_sign_in_at)}`:'never signed in'}</small></>}</td>
      {!native&&<td>{member.disabled_at?<button disabled={action.busy} onClick={()=>update(member,{disabled:false},`Enable ${member.email}? They can sign in again with their current role.`)}>Enable</button>:<button className="danger" disabled={action.busy} onClick={()=>update(member,{disabled:true},`Disable ${member.email}? Their browser sessions and API keys are revoked at once.`)}>Disable</button>}</td>}
    </tr>)}</tbody></table></div>
    {native?<p className="notice">Manage members and invitations in a browser signed in to this workspace. API keys cannot change the team.</p>:<Invitations/>}
    <p className="muted">Emails listed in the server's <code>ADMIN_EMAILS</code> are always admins and are managed there. The workspace always keeps at least one enabled admin.</p>
  </>;
}
function Invitations() {
  const invitations=useResource(`${API}/invitations`,invitationsSchema);
  const [email,setEmail]=useState('');const [role,setRole]=useState('member');const [created,setCreated]=useState<z.infer<typeof invitationSchema>>();const action=useAction();
  const status=(invite:z.infer<typeof invitationsSchema>[number])=>invite.accepted_at?'Accepted':invite.revoked_at?'Revoked':new Date(invite.expires_at)<new Date()?'Expired':'Pending';
  return <>
    <section className="settings-card"><h2>Invite a teammate</h2><p className="muted">An invitation is bound to the email address, expires after seven days and is used by signing in with that email. A new invitation for the same email replaces the outstanding one.</p><ErrorNotice message={action.error}/>
      <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{const value=await api(`${API}/invitations`,'POST',{email:email.trim(),role},undefined,invitationSchema);setCreated(value);setEmail('');await invitations.refresh();});}}>
        <div className="form-row"><label>Email<input type="email" required value={email} onChange={e=>setEmail(e.target.value)}/></label><label>Role<select value={role} onChange={e=>setRole(e.target.value)}>{roles.map(item=><option key={item}>{item}</option>)}</select></label></div><button className="primary" disabled={action.busy}>Invite</button>
      </form>
      {created&&<div className="notice" role="status"><p>Invited <strong>{created.email}</strong> as {created.role} until {date(created.expires_at)}. Ask them to sign in with that email at:</p><input readOnly aria-label="Sign-in address" value={created.sign_in_url} onFocus={e=>e.target.select()}/><button onClick={()=>void action.run(()=>navigator.clipboard.writeText(created.sign_in_url))}>Copy sign-in address</button></div>}
    </section>
    <section className="settings-card"><h2>Invitations</h2><ErrorNotice message={invitations.error}/><Loading loading={invitations.loading}/>
      <div className="table-wrap"><table><thead><tr><th>Email</th><th>Role</th><th>Expiry</th><th>Status</th></tr></thead><tbody>{invitations.data?.length===0&&<tr><td colSpan={4} className="muted">No invitations yet.</td></tr>}{invitations.data?.map(invite=><tr key={invite.id}><td>{invite.email}</td><td>{invite.role}</td><td>{date(invite.expires_at)}</td><td>{status(invite)==='Pending'?<button disabled={action.busy} onClick={()=>{if(confirm(`Revoke the invitation for ${invite.email}?`))void action.run(async()=>{await api(`${API}/invitations/${invite.id}`,'DELETE');await invitations.refresh();});}}>Revoke invitation</button>:status(invite)}</td></tr>)}</tbody></table></div>
    </section>
  </>;
}
/** The caller's account: their API keys, device approval and signed-in browsers. */
export function AccountPage() {
  const {me}=useWorkspace();
  return <main className="workspace page settings-page"><header className="page-header"><div><div className="eyebrow">Account</div><h1>{me.user.display_name}</h1><p>{me.user.email} · {me.user.role}</p></div></header>
    <h2>API keys</h2><p className="muted">Keys let scripts, the starkbot CLI and the eval harness act as you. A key never has more authority than your role, and changing your role or disabling your account revokes it.</p>
    <ApiKeys/>
    {!native&&<section className="settings-card"><h2>Approve a device</h2><p className="muted">Signing in from the starkbot CLI shows a code; approve it here to issue that device a key.</p><Link className="button" to="/device">Approve a device code</Link></section>}
    <SessionManagement/>
  </main>;
}
function ApiKeys() {
  const {me,admin}=useWorkspace();const keys=useResource(native?null:`${API}/keys`,keysSchema);
  const scopes=me.user.role==='admin'?['read','control','admin']:me.user.role==='member'?['read','control']:['read'];
  const [name,setName]=useState('');const [scope,setScope]=useState(scopes.includes('control')?'control':'read');const [days,setDays]=useState(90);const [secret,setSecret]=useState('');const action=useAction();
  if(native)return <p className="notice">Create and manage API keys in the browser. API keys cannot create more keys.</p>;
  return <><ErrorNotice message={action.error||keys.error}/>
    <form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{const value=await api(`${API}/keys`,'POST',{name:name.trim(),scope,expires_in_days:days},undefined,z.object({key:z.string()}));setSecret(value.key);setName('');await keys.refresh();});}}><h2>Create an API key</h2><div className="form-row">
      <label>Name<input required value={name} onChange={e=>setName(e.target.value)} maxLength={100}/></label><label>Scope<select value={scope} onChange={e=>setScope(e.target.value)}>{scopes.map(item=><option key={item} value={item}>{item[0].toUpperCase()+item.slice(1)}</option>)}</select></label><label>Expires in days<input type="number" required min={1} max={365} value={days} onChange={e=>setDays(Number(e.target.value))}/></label>
    </div><button className="primary" disabled={action.busy}>Create key</button></form>
    {secret&&<section className="notice"><h2>Copy this key now</h2><p>It will never be shown again. Do not paste it into chats, agent prompts or task notes.</p><input aria-label="New API key revealed once" readOnly value={secret} onFocus={e=>e.target.select()}/><button onClick={()=>void action.run(()=>navigator.clipboard.writeText(secret))}>Copy key</button><button onClick={()=>setSecret('')}>I stored it securely</button></section>}
    <Loading loading={keys.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Name</th>{admin&&<th>Owner</th>}<th>Scope</th><th>Created</th><th>Expiry</th><th>Action</th></tr></thead><tbody>{keys.data?.length===0&&<tr><td colSpan={admin?6:5} className="muted">No keys yet.</td></tr>}{keys.data?.map(key=><tr key={key.id}><td>{key.name}</td>{admin&&<td>{key.user_id===me.user.id?'You':key.email}</td>}<td>{key.scope}</td><td>{date(key.created_at)}</td><td>{date(key.expires_at)}</td><td>{key.revoked_at?'Revoked':<button className="danger" disabled={action.busy} onClick={()=>{if(confirm(`Revoke key "${key.name}"? Anything using it stops working immediately.`))void action.run(async()=>{await api(`${API}/keys/${key.id}`,'DELETE');await keys.refresh();});}}>Revoke</button>}</td></tr>)}</tbody></table></div>
  </>;
}
function SessionManagement() {
  const sessions=useResource(native?null:`${API}/auth/sessions`,browserSessionsSchema);const action=useAction();
  if(native)return null;
  return <section className="settings-card"><h2>Signed-in browsers</h2><p className="muted">Revoking a browser signs it out. API keys are managed above.</p><ErrorNotice message={sessions.error||action.error}/>{sessions.data?.map(session=><article className="section-title" key={session.id}><div><strong>{session.current?'This browser':'Browser session'}</strong><p className="muted">Started {date(session.created_at)} · expires {date(session.expires_at)}</p></div>{session.revoked_at?<span>Revoked</span>:<button onClick={()=>{if(confirm('Revoke this browser session?'))void action.run(async()=>{await api(`${API}/auth/sessions/${session.id}`,'DELETE');if(session.current)location.assign('/sign-in');else await sessions.refresh();});}}>Revoke session</button>}</article>)}<button className="danger" onClick={()=>{if(confirm('Sign out every browser, including this one?'))void action.run(async()=>{await api(`${API}/auth/sessions/revoke-all`,'POST',{});location.assign('/sign-in');});}}>Sign out all browsers</button></section>;
}
/** How to drive one bot's Agent Chat with an API key, plus the caller's keys. */
export function BotApiKeys() {
  const {bot,base,root}=useBotScope();const origin=serverOrigin();
  const env=`STARKBOT_URL=${origin}\nSTARKBOT_BOT_ID=${bot.id}\nSTARKBOT_API_KEY=sbe_…   # the key shown once below`;
  return <main className="workspace page settings-page"><header className="page-header"><div><div className="eyebrow">Bot API</div><h1>API keys</h1><p>Keys let scripts, the starkbot CLI and the eval harness use {bot.name}'s Agent Chat as you. They are yours, not the bot's: they work for every bot and never grant more than your role.</p></div><Link to={`${root}/agent`}>Back to Agent Chat</Link></header>
    <section className="settings-card"><h2>Use a key</h2><dl className="key-facts"><dt>Bot ID</dt><dd><code>{bot.id}</code></dd><dt>Agent Chat API base</dt><dd><code>{`${origin}${base}`}</code></dd></dl>
      <p className="muted">Send <code>Authorization: Bearer &lt;key&gt;</code>. For evals, export these (<code>STARKBOT_BOT_ID</code> also takes the bot's exact name) and run, for example, <code>cargo run -p starkbot-evals -- suite evals/suites/chat-basics.json --live --output DIR</code>:</p><pre>{env}</pre></section>
    <ApiKeys/>
  </main>;
}
/** The workspace's connections as one bot sees them: every bot runs on the same instance-level provider and Buildr accounts. */
export function BotConnections() {
  const {bot,root}=useBotScope();
  return <main className="workspace page settings-page"><header className="page-header"><div><div className="eyebrow">Connections</div><h1>Connections</h1><p>{bot.name} runs on the workspace's provider and Buildr connections, shared by every bot. Admins manage them.</p></div><Link to={root}>Back to bot overview</Link></header><Integrations/></main>;
}
const services=[{kind:'openai',label:'OpenAI',description:'Inference for GPT models, including the default GPT-6 Luna.'},{kind:'anthropic',label:'Anthropic',description:'Inference for Claude models.'},{kind:'buildr',label:'Buildr',description:'Remote workspaces for coding tools. Not required for conversational inference.'}] as const;
function Integrations() {
  const {admin}=useWorkspace();const integrations=useResource(`${API}/integrations`,integrationsSchema,'instance',INSTANCE,undefined,instanceEvents.integrations);
  const ready=!!integrations.data&&!integrations.loading&&!integrations.error;
  return <><p className="muted">Credentials are verified upstream, encrypted by the server and write-only. One live connection per service serves every bot. Model availability depends on the connected provider account.</p><ErrorNotice message={integrations.error}/><Loading loading={integrations.loading}/>
    {native&&admin&&<p className="notice">API keys cannot manage connections. <a href={`${serverOrigin()}/admin/connections`} target="_blank" rel="noreferrer">Open Admin › Connections in your browser</a>.</p>}
    {!admin&&<p className="notice">Ask an admin to connect or revoke provider credentials.</p>}
    <div className="integration-grid"><ChatGPTPlanCard connection={integrations.data?.find(item=>item.kind==='chatgpt')} ready={ready} changed={integrations.refresh}/>{services.map(service=><IntegrationCard key={service.kind} {...service} connections={integrations.data?.filter(item=>item.kind===service.kind)||[]} ready={ready} changed={integrations.refresh}/>)}</div>
  </>;
}
function IntegrationCard({kind,label,description,connections,ready,changed}:{kind:string;label:string;description:string;connections:Integration[];ready:boolean;changed:()=>Promise<void>}) {
  const {admin}=useWorkspace();const [secret,setSecret]=useState('');const action=useAction();
  const canManage=admin&&!native;
  return <article className="settings-card integration-card" data-provider={kind}><h2>{label}{kind==='buildr'?' remote workspaces':' API key'}</h2><p>{description}</p><p className="badge" role="status">{!ready?'Connection status unavailable':connections.length?'Connected':'Not connected'}</p><ErrorNotice message={action.error}/>
    {connections.map(item=><section key={item.id}><h3>{item.name}</h3><p>Version {item.version} · connected {date(item.created_at)}</p>{canManage&&<button className="danger" disabled={action.busy||!ready} onClick={()=>{if(confirm(`Revoke the ${label} connection? New remote effects using it will be blocked. Existing runs will not switch accounts.`))void action.run(async()=>{await api(`${API}/integrations/${item.id}`,'DELETE');await changed();});}}>Revoke {label} connection</button>}</section>)}
    {canManage&&connections.length===0&&<form aria-label={`Connect ${label}`} onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${API}/integrations`,'POST',{kind,secret});setSecret('');await changed();});}}><fieldset disabled={action.busy||!ready}><legend>Connect {label}</legend><label>{label} API key<input type="password" required autoComplete="off" spellCheck={false} value={secret} onChange={e=>setSecret(e.target.value)}/></label><p className="muted">Write-only: this key is never shown again after saving. Do not paste credentials into chat or task notes.</p><button className="primary" disabled={!secret.trim()}>Verify and connect {label}</button></fieldset></form>}
    {connections.length>0&&<p className="muted">Revoke the current connection before replacing it. Existing runs never silently switch accounts.</p>}
    {kind==='buildr'&&<p className="muted">Adding compute applies to a new turn, not an existing run.</p>}
  </article>;
}
function Usage() {
  const {admin}=useWorkspace();const usage=useResource(`${API}/usage`,usageSchema);const settings=useResource(`${API}/settings`,settingsSchema);
  const [limit,setLimit]=useState('');const [policy,setPolicy]=useState<z.infer<typeof policySchema>>();const [dirty,setDirty]=useState(false);const action=useAction();
  useEffect(()=>{if(settings.data&&!dirty){setLimit(settings.data.budget.monthly_token_limit?.toString()||'');setPolicy(settings.data.policy);}},[settings.data,dirty]);
  return <><h1>Budget, policy & usage</h1><ErrorNotice message={action.error||usage.error||settings.error}/><Loading loading={settings.loading||usage.loading}/>
    {usage.data&&<><p className="muted">Period starting {date(usage.data.period_start)} (UTC calendar month)</p><div className="metric-grid">{[['Input',usage.data.input_tokens],['Output',usage.data.output_tokens],['Cache read',usage.data.cache_read_tokens],['Cache write',usage.data.cache_write_tokens],['Total tokens',usage.data.total_tokens]].map(([name,value])=><article className="metric" key={name}><span>{name}</span><strong>{Number(value).toLocaleString()}</strong></article>)}</div>{usage.data.limit_reached&&<p className="notice error">The workspace token limit is reached. New inference is blocked until next month or a higher limit.</p>}</>}
    {settings.data&&policy&&<form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${API}/budget`,'PUT',{monthly_token_limit:limit?Number(limit):null});await api(`${API}/policy`,'PUT',policy);setDirty(false);await Promise.all([settings.refresh(),usage.refresh()]);});}}><h2>Spending and effect boundaries</h2><fieldset disabled={!admin||native}><legend>Allowed session permissions</legend><label>Monthly token limit (blank means no cap)<input type="number" min={0} step={1} value={limit} onChange={e=>{setDirty(true);setLimit(e.target.value);}}/></label>{Object.keys(policy).map(key=>{const field=key as keyof typeof policy;return <label className="check" key={key}><input type="checkbox" checked={policy[field]} onChange={e=>{setDirty(true);setPolicy({...policy,[field]:e.target.checked});}}/>{key.replace('allow_','').replaceAll('_',' ')}</label>;})}<p className="muted">Sessions can only narrow this policy. Remote shell permits arbitrary code/network access. Publication and previews require explicit policy and approval. Changing policy does not erase existing evidence.</p></fieldset>{admin&&!native&&<button className="primary" disabled={action.busy}>Save workspace policy</button>}</form>}
    <button onClick={()=>void action.run(async()=>{await Promise.all([usage.refresh(),settings.refresh()]);})}>Refresh usage</button>
  </>;
}
function Backup() {
  return <><h1>Backup</h1><p className="muted">Download a consistent snapshot of the whole workspace database (a tar with <code>starkbot.db</code>). Stored connection secrets and Secrets Store values can only be read with the server's encryption keys: include them only if you keep the archive as private as the server's data volume. Keys set in the server environment are never included; the archive's <code>BACKUP_NOTICE.txt</code> names any key it lacks.</p>
    {native?<p className="notice">Download backups in a browser signed in as an admin.</p>:<div className="inline-actions"><a className="button primary" href={`${API}/admin/backup`} download>Download backup</a><a className="button" href={`${API}/admin/backup?include_keys=true`} download>Download with encryption keys</a></div>}
    <p className="muted">Operators can also run <code>web backup</code> on the server; continuous replication is configured with Litestream.</p></>;
}
