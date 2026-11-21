import { useEffect, useState } from 'react';
import { Link, NavLink, useParams } from 'react-router-dom';
import { z } from 'zod';
import { api, native } from './transport';
import { date, integrationSchema, memberSchema, policySchema, projectListSchema, projectSchema } from './models';
import { ErrorNotice, Loading, useAction, useOrg, useResource } from './state';
import { InvitationManagement, SessionManagement } from './IdentitySettings';
const membersSchema=z.array(memberSchema);
const integrationsSchema=z.array(integrationSchema);
const projectsSchema=projectListSchema;
const keysSchema=z.array(z.object({id:z.string(),name:z.string(),scope:z.string(),expires_at:z.string().nullish(),revoked_at:z.string().nullish()}));
const usageSchema=z.object({period_start:z.string(),input_tokens:z.number(),output_tokens:z.number(),cache_read_tokens:z.number(),cache_write_tokens:z.number(),total_tokens:z.number(),monthly_token_limit:z.number().nullish(),limit_reached:z.boolean()});
const settingsSchema=z.object({budget:z.object({monthly_token_limit:z.number().nullish()}),policy:policySchema});

export function SettingsPage() {
  const {orgId}=useOrg();
  const {section='members'}=useParams();
  return <main className="workspace split">
    <aside className="sidebar"><h2>Organization settings</h2>
      {[['members','Members & invites'],['integrations','Integrations & projects'],['keys','Keys & browser sessions'],['usage','Usage & policy']].map(([path,label])=>
        <NavLink className="resource-link" key={path} to={`/orgs/${orgId}/settings/${path}`}>{label}</NavLink>)}
    </aside>
    <section className="main-panel settings-page">
      {section==='members'?<Members/>:section==='integrations'?<Integrations/>:section==='keys'?<Keys/>:section==='usage'?<Usage/>:<h1>Settings section not found</h1>}
    </section>
  </main>;
}
function Members() {
  const {base,admin,me}=useOrg();
  const members=useResource(`${base}/members`,membersSchema);
  const [email,setEmail]=useState('');
  const [role,setRole]=useState('member');
  const [invite,setInvite]=useState('');
  const action=useAction();
  return <>
    <h1>Members & invitations</h1>
    <ErrorNotice message={action.error||members.error}/><Loading loading={members.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Person</th><th>Role</th>{admin&&!native&&<th>Actions</th>}</tr></thead>
      <tbody>{members.data?.map(member=><tr key={member.id}>
        <td><strong>{member.display_name||member.email||member.user_id}</strong><small>{member.email}</small></td>
        <td>{admin&&!native?<select aria-label={`Role for ${member.display_name||member.email}`} value={member.role} onChange={e=>{
          const nextRole=e.target.value;
          if(confirm(`Change this member's role to ${nextRole}?`)) void action.run(async()=>{await api(`${base}/members/${member.id}`,'PATCH',{role:nextRole});await members.refresh();});
        }}>{['viewer','member','admin','owner'].map(item=><option key={item}>{item}</option>)}</select>:member.role}</td>
        {admin&&!native&&<td><button className="danger" onClick={()=>{
          if(confirm('Remove this member and invalidate their organization access?'))void action.run(async()=>{await api(`${base}/members/${member.id}`,'PATCH',{remove:true});await members.refresh();});
        }}>Remove</button></td>}
      </tr>)}</tbody></table></div>
    {admin&&!native&&<section className="settings-card"><h2>Invite a teammate</h2>
      <p className="muted">Invitations are email-bound, expiring and single-use. Share the link with the intended recipient.</p>
      <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
        const value=await api(`${base}/invitations`,'POST',{email,role},undefined,z.object({url:z.string(),expires_at:z.string()}));
        setInvite(value.url);setEmail('');
      });}}>
        <div className="form-row"><label>Email<input type="email" required value={email} onChange={e=>setEmail(e.target.value)}/></label>
          <label>Role<select value={role} onChange={e=>setRole(e.target.value)}>{['viewer','member','admin'].map(item=><option key={item}>{item}</option>)}</select></label></div>
        <button className="primary" disabled={action.busy}>Create invitation</button>
      </form>
      {invite&&<label>One-use invitation link<input readOnly value={invite} onFocus={e=>e.target.select()}/><button onClick={()=>void action.run(()=>navigator.clipboard.writeText(invite))}>Copy invite link</button></label>}
    </section>}
    <InvitationManagement/>
    {native&&<p className="notice">Authority administration requires a browser Google session; API keys cannot mint memberships, invitations or keys.</p>}
    <p className="muted">Signed in as {me.user.email}. The server protects the last active owner.</p>
  </>;
}
function Keys() {
  const {base}=useOrg();
  const keys=useResource(native?null:`${base}/keys`,keysSchema);
  const [name,setName]=useState('');const [scope,setScope]=useState('control');const [days,setDays]=useState(30);const [secret,setSecret]=useState('');
  const action=useAction();
  return <>
    <h1>Personal API keys</h1><p>Keys are bound to your current membership and this organization. They never grant broader authority than your role.</p>
    <ErrorNotice message={action.error||keys.error}/>
    {native?<p className="notice">Manage keys from a browser Google session. Native credentials cannot create more credentials.</p>:<>
      <form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{
        const value=await api(`${base}/keys`,'POST',{name,scope,expires_in_days:days},undefined,z.object({key:z.string()}));setSecret(value.key);setName('');await keys.refresh();
      });}}>
        <h2>Create scoped key</h2><div className="form-row">
          <label>Name<input required value={name} onChange={e=>setName(e.target.value)} maxLength={100}/></label>
          <label>Scope<select value={scope} onChange={e=>setScope(e.target.value)}><option value="read">Read</option><option value="control">Control</option></select></label>
          <label>Expires in days<input type="number" required min={1} max={90} value={days} onChange={e=>setDays(Number(e.target.value))}/></label>
        </div><button className="primary" disabled={action.busy}>Create key</button>
      </form>
      {secret&&<section className="notice"><h2>Copy this key now</h2><p>It will never be shown again. Do not paste it into chats, agent prompts or task notes.</p>
        <input aria-label="New API key revealed once" readOnly value={secret} onFocus={e=>e.target.select()}/>
        <button onClick={()=>void action.run(()=>navigator.clipboard.writeText(secret))}>Copy key</button><button onClick={()=>setSecret('')}>I stored it securely</button>
      </section>}
      <div className="table-wrap"><table><thead><tr><th>Name</th><th>Scope</th><th>Expiry</th><th>Action</th></tr></thead><tbody>
        {keys.data?.map(key=><tr key={key.id}><td>{key.name}</td><td>{key.scope}</td><td>{date(key.expires_at)}</td>
          <td>{key.revoked_at?'Revoked':<button className="danger" onClick={()=>{if(confirm('Revoke this key?'))void action.run(async()=>{await api(`${base}/keys/${key.id}`,'DELETE');await keys.refresh();});}}>Revoke</button>}</td>
        </tr>)}
      </tbody></table></div>
    </>}
    <SessionManagement/>
  </>;
}
function Integrations() {
  const {base,orgId,admin,canWrite}=useOrg();
  const integrations=useResource(`${base}/integrations`,integrationsSchema);const projects=useResource(`${base}/projects?limit=100`,projectsSchema,'org',orgId,'projects');
  const [kind,setKind]=useState('buildr');const [name,setName]=useState('');const [secret,setSecret]=useState('');
  const [projectName,setProjectName]=useState('');const [advanced,setAdvanced]=useState(false);const [source,setSource]=useState('empty');const [repo,setRepo]=useState('');const [integration,setIntegration]=useState('');const [workspace,setWorkspace]=useState('');
  const [createdProject,setCreatedProject]=useState<z.infer<typeof projectSchema>>();
  const action=useAction();
  return <>
    <h1>Integrations & projects</h1><p className="muted">Credentials are encrypted by the server and write-only. New organizations never inherit platform spending credentials.</p>
    <ErrorNotice message={action.error||integrations.error||projects.error}/>
    <div className="integration-grid">{integrations.data?.map(item=><article className="settings-card" key={item.id}>
      <div className="eyebrow">{item.kind}</div><h2>{item.name}</h2><p>Version {item.version} · connected {date(item.created_at)}</p>
      {admin&&<button className="danger" onClick={()=>{if(confirm('Revoke this integration? New remote effects using it will be blocked.'))void action.run(async()=>{await api(`${base}/integrations/${item.id}`,'DELETE');await integrations.refresh();});}}>Revoke integration</button>}
    </article>)}</div>
    {admin&&<form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${base}/integrations`,'POST',{kind,name,secret});setSecret('');setName('');await integrations.refresh();});}}>
      <h2>Connect an integration</h2><div className="form-row">
        <label>Service<select value={kind} onChange={e=>setKind(e.target.value)}><option value="buildr">Buildr remote workspaces</option><option value="anthropic">Anthropic inference</option><option value="openai">OpenAI inference</option></select></label>
        <label>Display name<input required value={name} onChange={e=>setName(e.target.value)}/></label>
      </div><label>API credential<input type="password" required autoComplete="off" value={secret} onChange={e=>setSecret(e.target.value)}/></label>
      <p className="muted">One active connection per service. Revoke an existing integration before replacing it.</p><button className="primary" disabled={action.busy}>Verify and connect</button>
    </form>}
    <h2>Projects</h2><p className="muted">Create a project with just a name. Each project has its own chat channel, agent sessions and boards. Credentials and repository setup are optional.</p>
    <Loading loading={projects.loading}/>
    <div className="table-wrap"><table><thead><tr><th>Project</th><th>Source</th><th>Repository</th><th>Conversation</th></tr></thead><tbody>
      {projects.data?.projects.map(project=><tr key={project.id}><td><Link to={`/orgs/${orgId}/projects/${project.id}/agent`}>{project.name}</Link></td><td>{project.source_kind}</td><td>{project.repo||'No repository'}</td><td><Link to={`/orgs/${orgId}/chat/${project.channel_id}`}># {project.name}</Link></td></tr>)}
    </tbody></table></div>
    {projects.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(projects.loadMore)}>Load more projects</button>}
    <Link to={`/orgs/${orgId}/projects`}>Choose a project</Link>
    {canWrite&&<form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{
      const project=await api(`${base}/projects`,'POST',{name:projectName,...(advanced?{source_kind:source,repo:source==='repo'?repo:null,...(integration?{integration_id:integration}:{}),...(workspace?{workspace_id:workspace}:{})}:{})},undefined,projectSchema);
      setCreatedProject(project);setProjectName('');setRepo('');setWorkspace('');await projects.refresh();
    });}}>
      <h2>Create project</h2><label>Project name<input required maxLength={200} value={projectName} onChange={e=>setProjectName(e.target.value)}/></label>
      <label className="check"><input type="checkbox" checked={advanced} onChange={e=>setAdvanced(e.target.checked)}/>Optional repository and workspace settings</label>
      {advanced&&<><div className="form-row">
        <label>Source<select value={source} onChange={e=>setSource(e.target.value)}><option value="empty">No repository</option><option value="repo">Repository</option></select></label>
        <label>Buildr integration (optional)<select value={integration} onChange={e=>setIntegration(e.target.value)}><option value="">Configure when needed</option>{integrations.data?.filter(item=>item.kind==='buildr').map(item=><option value={item.id} key={item.id}>{item.name}</option>)}</select></label>
      </div>
      {source==='repo'&&<label>Repository URL<input required type="url" value={repo} onChange={e=>setRepo(e.target.value)} placeholder="https://github.com/team/project"/></label>}
      <label>Existing workspace ID (optional)<input value={workspace} onChange={e=>setWorkspace(e.target.value)}/></label><p className="muted">Existing workspaces must be verified against the selected Buildr account and cannot be borrowed across organizations.</p></>}
      <button className="primary" disabled={action.busy}>Create project</button>
    </form>}
    {createdProject&&<p className="notice" role="status">Created {createdProject.name}. <Link to={`/orgs/${orgId}/projects/${createdProject.id}/agent`}>Open project</Link> · <Link to={`/orgs/${orgId}/chat/${createdProject.channel_id}`}>Open project channel</Link></p>}
  </>;
}
function Usage() {
  const {base,admin}=useOrg();const usage=useResource(`${base}/usage`,usageSchema);const settings=useResource(`${base}/settings`,settingsSchema);
  const [limit,setLimit]=useState('');const [policy,setPolicy]=useState<z.infer<typeof policySchema>>();const [dirty,setDirty]=useState(false);const action=useAction();
  useEffect(()=>{if(settings.data&&!dirty){setLimit(settings.data.budget.monthly_token_limit?.toString()||'');setPolicy(settings.data.policy);}},[settings.data,dirty]);
  return <>
    <h1>Usage & execution policy</h1><ErrorNotice message={action.error||usage.error||settings.error}/>
    {usage.data&&<>
      <p className="muted">Period starting {date(usage.data.period_start)}</p><div className="metric-grid">
        {[['Input',usage.data.input_tokens],['Output',usage.data.output_tokens],['Cache read',usage.data.cache_read_tokens],['Cache write',usage.data.cache_write_tokens],['Total tokens',usage.data.total_tokens]].map(([name,value])=><article className="metric" key={name}><span>{name}</span><strong>{Number(value).toLocaleString()}</strong></article>)}
      </div>{usage.data.limit_reached&&<p className="notice error">Organization token limit reached. New inference is blocked.</p>}
    </>}
    {settings.data&&policy&&<form className="settings-card" onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${base}/budget`,'PUT',{monthly_token_limit:limit?Number(limit):null});await api(`${base}/policy`,'PUT',policy);setDirty(false);await Promise.all([settings.refresh(),usage.refresh()]);});}}>
      <h2>Spending and effect boundaries</h2><fieldset disabled={!admin}><legend>Allowed session permissions</legend>
        <label>Monthly token limit (blank means no org cap)<input type="number" min={0} step={1} value={limit} onChange={e=>{setDirty(true);setLimit(e.target.value);}}/></label>
        {Object.keys(policy).map(key=>{const field=key as keyof typeof policy;return <label className="check" key={key}><input type="checkbox" checked={policy[field]} onChange={e=>{setDirty(true);setPolicy({...policy,[field]:e.target.checked});}}/>{key.replace('allow_','').replaceAll('_',' ')}</label>;})}
        <p className="muted">Remote shell permits arbitrary code/network access. Publication and previews require explicit policy and approval. Changing policy does not erase existing evidence.</p>
      </fieldset>{admin&&<button className="primary" disabled={action.busy}>Save organization policy</button>}
    </form>}
    <button onClick={()=>void action.run(async()=>{await Promise.all([usage.refresh(),settings.refresh()]);})}>Refresh usage</button>
  </>;
}
