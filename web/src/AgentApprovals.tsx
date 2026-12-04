import type { RefObject } from 'react';
import { date, pretty, type Approval, type ApprovalResolution } from './models';
import { PlanReviewCard } from './PlanReview';
import { ErrorNotice } from './state';

/** Run approvals: `propose_plan` gets a plan review card, everything else the exact-action approve/deny row. */
export function AgentApprovals({approvals, region, dialog, closeDialog, error, busy, canWrite, run, resolve, openPlan}: {
 approvals: Approval[]; region: RefObject<HTMLElement | null>; dialog: boolean; closeDialog: () => void; error: string; busy: boolean; canWrite: boolean;
 /** Runs a page-level action (busy state + error notice). */
 run: (task: () => Promise<void>) => void;
 resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>; openPlan: (approval: Approval) => void;
}) {
 return <section className={`agent-approvals${dialog ? ' agent-approvals-mobile' : ''}`} ref={region} tabIndex={-1} aria-label="Action approvals" role={dialog ? 'dialog' : undefined} aria-modal={dialog ? true : undefined}>
  {dialog && <header className="agent-approval-header"><h2>Action approvals</h2><button onClick={closeDialog}>Close approvals</button></header>}
  {dialog && <ErrorNotice message={error}/>}
  {approvals.map(approval => approval.tool_call.name === 'propose_plan' ? <PlanReviewCard key={approval.id} approval={approval} canWrite={canWrite} open={() => openPlan(approval)} resolve={resolve}/> : <section className={`approval agent-approval ${approval.status === 'pending' ? 'agent-approval-pending' : ''}`} key={approval.id}>
   <h3>{approval.status === 'pending' ? 'Approval needed' : `Action approval · ${approval.status}`}</h3>
   <p><strong>{approval.tool_call.name}</strong> · expires {date(approval.expires_at)}</p>
   {approval.tool_call.name === 'publish_repository' && <p>Approves publishing the workspace's <code>app</code> checkout to a new GitHub repository: Git initialization, staging and commit, creation of the repository and push of the exact source snapshot below. Private unless visibility explicitly says public; public makes this source visible to everyone. Provisioning consent does not approve publication.</p>}
   <details open={approval.status === 'pending'}><summary>Exact action details</summary><pre>{pretty(approval.tool_call.arguments)}</pre>{approval.tool_call.name === 'publish_repository' && <><p>Target checkout, workspace and owned publication branch</p><pre>{pretty(approval.binding)}</pre></>}</details>
   {approval.status === 'pending' && canWrite && <div className="inline-actions">{[true, false].map(approved => <button className={approved ? 'primary' : ''} key={String(approved)} disabled={busy} onClick={() => run(() => resolve(approval, {approved}))}>{approved ? 'Approve this exact action' : 'Deny'}</button>)}</div>}
   {approval.status === 'pending' && !canWrite && <p className="muted">A project member with write access must resolve this approval.</p>}
  </section>)}
 </section>;
}
