import { useEffect, useState } from 'react';
import { Link, NavLink, useParams } from 'react-router-dom';
import { z } from 'zod';
import { api, native, serverOrigin } from './transport';
import { date, integrationSchema, memberSchema, policySchema } from './models';
import { ErrorNotice, Loading, SecondarySidebar, useAction, useProjectScope, useResource } from './state';
import { InvitationManagement, SessionManagement } from './IdentitySettings';
const membersSchema=z.array(memberSchema);
const integrationsSchema=z.array(integrationSchema);
const keysSchema=z.array(z.object({id:z.string(),name:z.string(),scope:z.string(),created_at:z.string(),expires_at:z.string().nullish(),revoked_at:z.string().nullish()}));
const usageSchema=z.object({period_start:z.string(),input_tokens:z.number(),output_tokens:z.number(),cache_read_tokens:z.number(),cache_write_tokens:z.number(),total_tokens:z.number(),monthly_token_limit:z.number().nullish(),limit_reached:z.boolean()});
const settingsSchema=z.object({budget:z.object({monthly_token_limit:z.number().nullish()}),policy:policySchema});

export function SettingsPage() {
  const {projectId,admin}=useProjectScope();const {section='members'}=useParams();
  return <main className="workspace split"><SecondarySidebar label="Project settings"><h2>Project settings</h2>
    {[['members','Members & invites'],['integrations','Integrations'],['keys','Keys & account'],['usage','Budget & policy']].map(([path,label])=><NavLink className="resource-link" key={path} to={`/projects/${projectId}/settings/${path}`}>{label}</NavLink>)}
    {admin&&<NavLink className="resource-link" to={`/projects/${projectId}/admin`}>Admin dashboard</NavLink>}
    </SecondarySidebar><section className="main-panel settings-page">{section==='members'?<Members/>:section==='integrations'?<Integrations/>:section==='keys'?<Keys/>:section==='usage'?<Usage/>:<h1>Settings section not found</h1>}</section></main>;
}
function Members() {
  const {base,admin,me,refreshAuthority}=useProjectScope();const members=useResource(`${base}/members`,membersSchema);
  const [email,setEmail]=useState('');const [role,setRole]=useState('member');const [invite,setInvite]=useState('');const action=useAction();
  const changed=async()=>{await Promise.all([members.refresh(),refreshAuthority()]);};
  return <><h1>Members & invitations</h1><ErrorNotice message={action.error||members.error}/><Loading loading={members.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Person</th><th>Role</th>{admin&&!native&&<th>Actions</th>}</tr></thead><tbody>{members.data?.map(member=><tr key={member.id}>
      <td><strong>{member.display_name||member.email||member.user_id}</strong><small>{member.email}</small></td>
      <td>{admin&&!native?<select aria-label={`Role for ${member.display_name||member.email}`} value={member.role} disabled={action.busy} onChange={e=>{const nextRole=e.target.value;if(confirm(`Change this member's role to ${nextRole}?`))void action.run(async()=>{await api(`${base}/members/${member.id}`,'PATCH',{role:nextRole});await changed();});}}>{['viewer','member','admin'].map(item=><option key={item}>{item}</option>)}</select>:member.role}</td>
      {admin&&!native&&<td><button className="danger" disabled={action.busy} onClick={()=>{if(confirm('Remove this member and invalidate their project access?'))void action.run(async()=>{await api(`${base}/members/${member.id}`,'PATCH',{remove:true});await changed();});}}>Remove</button></td>}
    </tr>)}</tbody></table></div>
    {admin&&!native&&<section className="settings-card"><h2>Invite a teammate</h2><p className="muted">Invitations are verified-email-bound, expiring and single-use. Share the link with the intended recipient.</p>
      <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{const value=await api(`${base}/invitations`,'POST',{email,role},undefined,z.object({url:z.string(),expires_at:z.string()}));setInvite(value.url);setEmail('');});}}>
        <div className="form-row"><label>Email<input type="email" required value={email} onChange={e=>setEmail(e.target.value)}/></label><label>Role<select value={role} onChange={e=>setRole(e.target.value)}>{['viewer','member','admin'].map(item=><option key={item}>{item}</option>)}</select></label></div><button className="primary" disabled={action.busy}>Create invitation</button>
      </form>{invite&&<label>One-use invitation link<input readOnly value={invite} onFocus={e=>e.target.select()}/><button onClick={()=>void action.run(()=>navigator.clipboard.writeText(invite))}>Copy invite link</button></label>}
    </section>}<InvitationManagement/>
    {native&&<p className="notice">Manage members and invitations in a browser signed in with Google. Native project keys cannot create memberships, invitations or keys.</p>}
    <p className="muted">Signed in as {me.user.email}. The project creator is an admin; the server protects the last active admin.</p>
  </>;
}
function Keys() {
  return <><h1>Personal project API keys</h1><p>Keys are bound to your current membership and this project. They never grant broader authority than your role.</p><ApiKeys/><SessionManagement/></>;
}
export function ApiKeys() {
  const {base}=useProjectScope();const keys=useResource(native?null:`${base}/keys`,keysSchema);
  const [name,setName]=useState('');const [scope,setScope]=useState('control');const [days,setDays]=useState(30);const [secret,setSecret]=useState('');const action=useAction();
  if(native)return <p className="notice">Create and manage credentials in the browser while signed in with Google. Native credentials cannot create more credentials.</p>;
  return <><ErrorNotice message={action.error||keys.error}/>
    <form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{const value=await api(`${base}/keys`,'POST',{name,scope,expires_in_days:days},undefined,z.object({key:z.string()}));setSecret(value.key);setName('');await keys.refresh();});}}><h2>Create scoped key</h2><div className="form-row">
      <label>Name<input required value={name} onChange={e=>setName(e.target.value)} maxLength={100}/></label><label>Scope<select value={scope} onChange={e=>setScope(e.target.value)}><option value="read">Read</option><option value="control">Control</option></select></label><label>Expires in days<input type="number" required min={1} max={90} value={days} onChange={e=>setDays(Number(e.target.value))}/></label>
    </div><button className="primary" disabled={action.busy}>Create key</button></form>
    {secret&&<section className="notice"><h2>Copy this key now</h2><p>It will never be shown again. Do not paste it into chats, agent prompts or task notes.</p><input aria-label="New API key revealed once" readOnly value={secret} onFocus={e=>e.target.select()}/><button onClick={()=>void action.run(()=>navigator.clipboard.writeText(secret))}>Copy key</button><button onClick={()=>setSecret('')}>I stored it securely</button></section>}
    <Loading loading={keys.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Name</th><th>Scope</th><th>Created</th><th>Expiry</th><th>Action</th></tr></thead><tbody>{keys.data?.length===0&&<tr><td colSpan={5} className="muted">No keys yet.</td></tr>}{keys.data?.map(key=><tr key={key.id}><td>{key.name}</td><td>{key.scope}</td><td>{date(key.created_at)}</td><td>{date(key.expires_at)}</td><td>{key.revoked_at?'Revoked':<button className="danger" disabled={action.busy} onClick={()=>{if(confirm(`Revoke key "${key.name}"? Anything using it stops working immediately.`))void action.run(async()=>{await api(`${base}/keys/${key.id}`,'DELETE');await keys.refresh();});}}>Revoke</button>}</td></tr>)}</tbody></table></div>
  </>;
}
export function BotApiKeys() {
  const {projectId,root}=useProjectScope();const origin=serverOrigin();const botId=root.split('/')[2];
  const env=`STARKBOT_URL=${origin}\nSTARKBOT_API_KEY=sbe_…   # the key shown once above`;
  return <main className="workspace project-picker settings-page"><header className="page-header"><div><div className="eyebrow">Bot API</div><h1>API keys</h1><p>Keys let scripts, the starkbot CLI and the eval harness use this bot's Agent Chat as you. They never grant more than your role, and they expire after at most 90 days.</p></div><Link to={`${root}/agent`}>Back to Agent Chat</Link></header>
    <ApiKeys/>
    <section className="settings-card"><h2>Use a key</h2><dl className="key-facts"><dt>Bot ID</dt><dd><code>{botId}</code></dd><dt>Project API base</dt><dd><code>{`${origin}/api/v2/projects/${projectId}`}</code></dd></dl>
      <p className="muted">Send <code>Authorization: Bearer &lt;key&gt;</code>. For evals, set the suite's <code>target.bot_id</code> to the bot ID and export:</p><pre>{env}</pre></section>
  </main>;
}
export function AdminDashboard() {
  const {admin,projectId,root}=useProjectScope();const botMode=root.startsWith('/bots/');
  return <main className="workspace project-picker settings-page"><header className="page-header"><div><div className="eyebrow">{botMode?'Bot connections':'Project admin'}</div><h1>{botMode?'Connections':'Admin dashboard'}</h1><p>{botMode?'Connect the provider this bot uses for its agent.':'Provider credentials and remote compute for this project.'}</p></div><Link to={botMode?`${root}/projects`:`/projects/${projectId}/settings`}>{botMode?'Back to projects':'Project settings'}</Link></header>{admin?<Integrations dashboard/>:<section className="notice"><h2>Project admin access required</h2><p>Ask a project admin to connect or revoke provider credentials. Your project role does not allow credential changes.</p></section>}</main>;
}
function Integrations({dashboard=false}:{dashboard?:boolean}) {
  const {base,admin,projectId}=useProjectScope();const integrations=useResource(`${base}/integrations`,integrationsSchema);
  return <>{!dashboard&&<h1>Project integrations</h1>}<p className="muted">Credentials are verified upstream, encrypted by the server and write-only. Each project connects its own provider and Buildr accounts. Model availability depends on the connected provider account.</p><ErrorNotice message={integrations.error}/><Loading loading={integrations.loading}/>
    {native&&<p className="notice">Project keys cannot manage integrations. <a href={`${serverOrigin()}/projects/${projectId}/admin`} target="_blank" rel="noreferrer">Open the admin dashboard in your browser</a> and sign in with Google as a project admin.</p>}
    {!admin&&<p className="notice">Ask a project admin to connect or revoke provider credentials.</p>}
    <div className="integration-grid">{([{kind:'openai',label:'OpenAI',description:'Inference for GPT models, including the default GPT-6 Luna.'},{kind:'anthropic',label:'Anthropic',description:'Inference for Claude models.'},{kind:'buildr',label:'Buildr',description:'Remote workspaces for coding tools. Not required for conversational inference.'}] as const).map(service=><IntegrationCard key={service.kind} {...service} connections={integrations.data?.filter(item=>item.kind===service.kind)||[]} ready={!!integrations.data&&!integrations.loading&&!integrations.error} changed={integrations.refresh}/>)}</div>
  </>;
}
function IntegrationCard({kind,label,description,connections,ready,changed}:{kind:string;label:string;description:string;connections:z.infer<typeof integrationSchema>[];ready:boolean;changed:()=>Promise<void>}) {
  const {base,admin}=useProjectScope();const [secret,setSecret]=useState('');const action=useAction();
  const canManage=admin&&!native;
  return <article className="settings-card integration-card" data-provider={kind}><h2>{label}{kind==='buildr'?' remote workspaces':' API key'}</h2><p>{description}</p><p className="badge" role="status">{!ready?'Connection status unavailable':connections.length?'Connected':'Not connected'}</p><ErrorNotice message={action.error}/>
    {connections.map(item=><section key={item.id}><h3>{item.name}</h3><p>Version {item.version} · connected {date(item.created_at)}</p>{canManage&&<button className="danger" disabled={action.busy||!ready} onClick={()=>{if(confirm(`Revoke ${label} integration? New remote effects using it will be blocked. Existing runs will not switch accounts.`))void action.run(async()=>{await api(`${base}/integrations/${item.id}`,'DELETE');await changed();});}}>Revoke {label} integration</button>}</section>)}
    {canManage&&connections.length===0&&<form aria-label={`Connect ${label}`} onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${base}/integrations`,'POST',{kind,secret});setSecret('');await changed();});}}><fieldset disabled={action.busy||!ready}><legend>Connect {label}</legend><label>{label} API key<input type="password" required autoComplete="off" spellCheck={false} value={secret} onChange={e=>setSecret(e.target.value)}/></label><p className="muted">Write-only: this key is never shown again after saving. Do not paste credentials into chat or task notes.</p><button className="primary" disabled={!secret.trim()}>Verify and connect {label}</button></fieldset></form>}
    {connections.length>0&&<p className="muted">Revoke the current connection before replacing it. Existing runs never silently switch accounts.</p>}
    {kind==='buildr'&&<p className="muted">Adding compute applies to a new turn, not an existing run.</p>}
  </article>;
}
function Usage() {
  const {base,admin}=useProjectScope();const usage=useResource(`${base}/usage`,usageSchema);const settings=useResource(`${base}/settings`,settingsSchema);
  const [limit,setLimit]=useState('');const [policy,setPolicy]=useState<z.infer<typeof policySchema>>();const [dirty,setDirty]=useState(false);const action=useAction();
  useEffect(()=>{if(settings.data&&!dirty){setLimit(settings.data.budget.monthly_token_limit?.toString()||'');setPolicy(settings.data.policy);}},[settings.data,dirty]);
  return <><h1>Budget & execution policy</h1><ErrorNotice message={action.error||usage.error||settings.error}/><Loading loading={settings.loading||usage.loading}/>
    {usage.data&&<><p className="muted">Period starting {date(usage.data.period_start)}</p><div className="metric-grid">{[['Input',usage.data.input_tokens],['Output',usage.data.output_tokens],['Cache read',usage.data.cache_read_tokens],['Cache write',usage.data.cache_write_tokens],['Total tokens',usage.data.total_tokens]].map(([name,value])=><article className="metric" key={name}><span>{name}</span><strong>{Number(value).toLocaleString()}</strong></article>)}</div>{usage.data.limit_reached&&<p className="notice error">Project token limit reached. New inference is blocked.</p>}</>}
    {settings.data&&policy&&<form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${base}/budget`,'PUT',{monthly_token_limit:limit?Number(limit):null});await api(`${base}/policy`,'PUT',policy);setDirty(false);await Promise.all([settings.refresh(),usage.refresh()]);});}}><h2>Spending and effect boundaries</h2><fieldset disabled={!admin}><legend>Allowed session permissions</legend><label>Monthly token limit (blank means no project cap)<input type="number" min={0} step={1} value={limit} onChange={e=>{setDirty(true);setLimit(e.target.value);}}/></label>{Object.keys(policy).map(key=>{const field=key as keyof typeof policy;return <label className="check" key={key}><input type="checkbox" checked={policy[field]} onChange={e=>{setDirty(true);setPolicy({...policy,[field]:e.target.checked});}}/>{key.replace('allow_','').replaceAll('_',' ')}</label>;})}<p className="muted">Remote shell permits arbitrary code/network access. Publication and previews require explicit policy and approval. Changing policy does not erase existing evidence.</p></fieldset>{admin&&<button className="primary" disabled={action.busy}>Save project policy</button>}</form>}
    <button onClick={()=>void action.run(async()=>{await Promise.all([usage.refresh(),settings.refresh()]);})}>Refresh usage</button>
  </>;
}
