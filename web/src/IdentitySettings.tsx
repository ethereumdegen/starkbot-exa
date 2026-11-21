import { z } from 'zod';
import { api, native } from './transport';
import { date } from './models';
import { ErrorNotice, useAction, useProjectScope, useResource } from './state';
const invitationsSchema=z.array(z.object({id:z.string(),email:z.string(),role:z.string(),expires_at:z.string(),accepted_at:z.string().nullish(),revoked_at:z.string().nullish()}));
const sessionsSchema=z.array(z.object({id:z.string(),created_at:z.string(),expires_at:z.string(),revoked_at:z.string().nullish(),current:z.boolean()}));
export function InvitationManagement() {
 const {base,admin}=useProjectScope();const invitations=useResource(admin&&!native?`${base}/invitations`:null,invitationsSchema);const action=useAction();
 if(!admin||native)return null;
 return <section className="settings-card"><h2>Outstanding invitations</h2><ErrorNotice message={invitations.error||action.error}/><button onClick={()=>void action.run(invitations.refresh)}>Refresh invitations</button><div className="table-wrap"><table><thead><tr><th>Email</th><th>Role</th><th>Expiry</th><th>Status</th></tr></thead><tbody>{invitations.data?.map(invite=><tr key={invite.id}><td>{invite.email}</td><td>{invite.role}</td><td>{date(invite.expires_at)}</td><td>{invite.accepted_at?'Accepted':invite.revoked_at?'Revoked':new Date(invite.expires_at)<new Date()?'Expired':<button onClick={()=>void action.run(async()=>{await api(`${base}/invitations/${invite.id}`,'DELETE');await invitations.refresh();})}>Revoke invitation</button>}</td></tr>)}</tbody></table></div></section>;
}
export function SessionManagement() {
 const sessions=useResource(native?null:'/api/v2/auth/sessions',sessionsSchema);const action=useAction();
 if(native)return null;
 return <section className="settings-card"><h2>Signed-in browser sessions</h2><p className="muted">Revoking a browser session signs it out of your account across all projects. Project API keys are managed separately.</p><ErrorNotice message={sessions.error||action.error}/>{sessions.data?.map(session=><article className="section-title" key={session.id}><div><strong>{session.current?'This browser':'Browser session'}</strong><p className="muted">Started {date(session.created_at)} · expires {date(session.expires_at)}</p></div>{session.revoked_at?<span>Revoked</span>:<button onClick={()=>{if(confirm('Revoke this browser session?'))void action.run(async()=>{await api(`/api/v2/auth/sessions/${session.id}`,'DELETE');if(session.current)location.assign('/login');else await sessions.refresh();});}}>Revoke session</button>}</article>)}<button className="danger" onClick={()=>{if(confirm('Sign out every browser, including this one?'))void action.run(async()=>{await api('/api/v2/auth/sessions/revoke-all','POST',{});location.assign('/login');});}}>Sign out all browsers</button></section>;
}
