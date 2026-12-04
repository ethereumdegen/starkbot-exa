import { useEffect, useState } from 'react';
import { z } from 'zod';
import { date, type Approval, type ApprovalResolution, type Plan } from './models';
import { Markdown } from './Markdown';
import { ErrorNotice, useAction } from './state';

const planArgs = z.object({title: z.string().catch('Untitled plan'), body: z.string().catch('')});
export const planOf = (approval: Approval) => planArgs.parse(approval.tool_call.arguments ?? {});
export const planStatusLabels: Record<Plan['status'], string> = {pending: 'Awaiting review', approved: 'Approved', consumed: 'Approved', denied: 'Changes requested', expired: 'Expired'};

/** Live "N left" countdown for an approval expiry (minute precision). */
export function useCountdown(expires: string) {
 const [now, setNow] = useState(Date.now);
 useEffect(() => { const timer = window.setInterval(() => setNow(Date.now()), 30000); return () => clearInterval(timer); }, []);
 const left = new Date(expires).getTime() - now;
 if (!(left > 0)) return 'expired';
 const minutes = Math.ceil(left / 60000), days = Math.floor(minutes / 1440), hours = Math.floor(minutes % 1440 / 60);
 return days ? `${days}d ${hours}h left` : hours ? `${hours}h ${minutes % 60}m left` : `${minutes}m left`;
}

/** Approve & execute / Request changes (with a note returned to the agent); read-only for viewers. */
function PlanDecision({approval, canWrite, resolve}: {approval: Approval; canWrite: boolean; resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>}) {
 const action = useAction();
 const [requesting, setRequesting] = useState(false), [note, setNote] = useState('');
 if (!canWrite) return <p className="muted">A project member with write access must review this plan.</p>;
 return <div className="agent-plan-decision">
  <ErrorNotice message={action.error}/>
  {requesting ? <form onSubmit={event => { event.preventDefault(); void action.run(async () => { await resolve(approval, {approved: false, note: note.trim()}); setRequesting(false); setNote(''); }); }}>
   <label>What should change?<textarea required autoFocus maxLength={4000} rows={4} value={note} onChange={event => setNote(event.target.value)} placeholder="Describe the changes the agent should make to this plan…"/></label>
   <div className="inline-actions"><button className="primary" type="submit" disabled={action.busy || !note.trim()}>Send change request</button><button type="button" disabled={action.busy} onClick={() => setRequesting(false)}>Cancel</button></div>
  </form> : <div className="inline-actions">
   <button className="primary" type="button" disabled={action.busy} onClick={() => void action.run(() => resolve(approval, {approved: true}))}>Approve &amp; execute</button>
   <button type="button" disabled={action.busy} onClick={() => setRequesting(true)}>Request changes</button>
  </div>}
 </div>;
}

/** Plan card shown in the approvals area instead of the generic approve/deny row. */
export function PlanReviewCard({approval, canWrite, open, resolve}: {approval: Approval; canWrite: boolean; open: () => void; resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>}) {
 const plan = planOf(approval);
 const countdown = useCountdown(approval.expires_at);
 const pending = approval.status === 'pending';
 return <section className={`approval agent-approval agent-plan-review${pending ? ' agent-approval-pending' : ''}`}>
  <h3>{pending ? 'Plan ready for review' : `Plan review · ${approval.status}`}</h3>
  <p><strong>{plan.title}</strong>{pending && <> · <span title={date(approval.expires_at)}>{countdown}</span></>}</p>
  <div className="inline-actions"><button type="button" onClick={open}>{pending ? 'Read the plan' : 'Open plan'}</button></div>
  {pending && <PlanDecision approval={approval} canWrite={canWrite} resolve={resolve}/>}
 </section>;
}

/** Full plan for review in the side panel / mobile dialog. */
export function PlanReviewPanel({approval, canWrite, resolve}: {approval: Approval; canWrite: boolean; resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>}) {
 const plan = planOf(approval);
 const countdown = useCountdown(approval.expires_at);
 return <article className="agent-plan-document">
  <header><span className="side-panel-eyebrow">Awaiting your review · <span title={date(approval.expires_at)}>{countdown}</span></span><h3>{plan.title}</h3></header>
  <Markdown text={plan.body}/>
  {approval.status === 'pending' && <PlanDecision approval={approval} canWrite={canWrite} resolve={resolve}/>}
 </article>;
}

/** Plans history list (newest first); selecting one shows its markdown. */
export function PlansHistory({plans, selected, select}: {plans: Plan[]; selected?: string; select: (id?: string) => void}) {
 const plan = plans.find(item => item.approval_id === selected);
 if (plan) return <article className="agent-plan-document">
  <button type="button" className="agent-plan-back" onClick={() => select(undefined)}>← All plans</button>
  <header><span className={`agent-plan-status agent-plan-status-${plan.status}`}>{planStatusLabels[plan.status]}</span><h3>{plan.title}</h3><small>{date(plan.created_at)}</small></header>
  {plan.note && <p className="agent-plan-note"><strong>Requested changes:</strong> {plan.note}</p>}
  <Markdown text={plan.body}/>
 </article>;
 return <ul className="agent-plan-list">{plans.map(item => <li key={item.approval_id}><button type="button" onClick={() => select(item.approval_id)}><strong>{item.title}</strong><span><span className={`agent-plan-status agent-plan-status-${item.status}`}>{planStatusLabels[item.status]}</span><small>{date(item.created_at)}</small></span></button></li>)}</ul>;
}
