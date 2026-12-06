import type { RefObject } from 'react';
import { date, pretty, type Approval, type ApprovalResolution } from './models';
import { PlanReviewCard } from './PlanReview';
import { ErrorNotice } from './state';
import { approvalSecrets, secretsAwaitingOthers, waitingText } from './approvalSecrets';

/** Run approvals: `propose_plan` gets a plan review card, everything else the exact-action approve/deny row
 *  (`adopt_checkout` with a summary of the uncommitted changes being adopted, `pull_request_review` with the
 *  review body and inline comments to be posted; a shell call injecting Secrets Store entries names them). */
export function AgentApprovals({approvals, region, dialog, closeDialog, error, busy, canWrite, userId, run, resolve, openPlan}: {
 approvals: Approval[]; region: RefObject<HTMLElement | null>; dialog: boolean; closeDialog: () => void; error: string; busy: boolean; canWrite: boolean;
 /** The signed-in user: only a secret's owner can resolve an approval that injects it. */
 userId: string;
 /** Runs a page-level action (busy state + error notice). */
 run: (task: () => Promise<void>) => void;
 resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>; openPlan: (approval: Approval) => void;
}) {
 return <section className={`agent-approvals${dialog ? ' agent-approvals-mobile' : ''}`} ref={region} tabIndex={-1} aria-label="Action approvals" role={dialog ? 'dialog' : undefined} aria-modal={dialog ? true : undefined}>
  {dialog && <header className="agent-approval-header"><h2>Action approvals</h2><button onClick={closeDialog}>Close approvals</button></header>}
  {dialog && <ErrorNotice message={error}/>}
  {approvals.map(approval => approval.tool_call.name === 'propose_plan' ? <PlanReviewCard key={approval.id} approval={approval} canWrite={canWrite} open={() => openPlan(approval)} resolve={resolve}/> : <section className={`approval agent-approval ${approval.status === 'pending' ? 'agent-approval-pending' : ''}`} key={approval.id}>
   {approval.tool_call.name === 'adopt_checkout' ? <AdoptionSummary approval={approval}/> : approval.tool_call.name === 'pull_request_review' ? <ReviewSummary approval={approval}/> : <>
   <h3>{approval.status === 'pending' ? 'Approval needed' : `Action approval · ${approval.status}`}</h3>
   <p><strong>{approval.tool_call.name}</strong> · expires {date(approval.expires_at)}</p></>}
   {approvalSecrets(approval.binding).length > 0 && <p className="agent-approval-secrets">Uses secrets: {approvalSecrets(approval.binding).map(secret => secret.owner ? `${secret.name} (owned by ${secret.owner})` : secret.name).join(', ')}</p>}
   {approval.tool_call.name === 'publish_repository' && <p>Approves publishing the workspace's <code>app</code> checkout to a new GitHub repository: Git initialization, staging and commit, creation of the repository and push of the exact source snapshot below. Private unless visibility explicitly says public; public makes this source visible to everyone. Provisioning consent does not approve publication.</p>}
   <details open={approval.status === 'pending'}><summary>Exact action details</summary><pre>{pretty(approval.tool_call.arguments)}</pre>{approval.tool_call.name === 'publish_repository' && <><p>Target checkout, workspace and owned publication branch</p><pre>{pretty(approval.binding)}</pre></>}</details>
   {approval.status === 'pending' && secretsAwaitingOthers(approval.binding, userId).length > 0 && <p className="notice" role="status">{waitingText(secretsAwaitingOthers(approval.binding, userId))}</p>}
   {approval.status === 'pending' && canWrite && !secretsAwaitingOthers(approval.binding, userId).length && <div className="inline-actions">{[true, false].map(approved => <button className={approved ? 'primary' : ''} key={String(approved)} disabled={busy} onClick={() => run(() => resolve(approval, {approved}))}>{approved ? 'Approve this exact action' : 'Deny'}</button>)}</div>}
   {approval.status === 'pending' && !canWrite && <p className="muted">A member with write access must resolve this approval.</p>}
  </section>)}
 </section>;
}

/** A checkout with uncommitted changes this session asks to adopt: orphaned (no lease holder) or left by an idle session (`previous`). */
function AdoptionSummary({approval}: {approval: Approval}) {
 const args = approval.tool_call.arguments as {repo?: string; dir?: string; branch?: string | null; files?: {status: string; path: string}[]; files_total?: number; for_call?: {name?: string}; previous?: string | null};
 const files = Array.isArray(args.files) ? args.files : [];
 const total = typeof args.files_total === 'number' ? args.files_total : files.length;
 const title = args.previous ? `Take over uncommitted changes from session ${args.previous} in ${args.repo ?? args.dir}` : `Adopt uncommitted changes in ${args.repo ?? args.dir}`;
 return <>
  <h3>{approval.status === 'pending' ? title : `${title} · ${approval.status}`}</h3>
  <p>Checkout <code>{args.dir}</code>{args.branch ? <> on <code>{args.branch}</code></> : null} has {total} uncommitted change{total === 1 ? '' : 's'} {args.previous ? <>left by idle session <code>{args.previous}</code>, which holds its lease</> : 'that no session owns (for example restored by a workspace checkpoint)'}. Approving lets this session take the checkout{args.for_call?.name ? <> to run <strong>{args.for_call.name}</strong></> : null}; the agent must then review these changes and either commit them deliberately or discard them. Denying leaves them untouched. Expires {date(approval.expires_at)}.</p>
  <ul className="agent-adoption-files">{files.map(file => <li key={file.path}><code>{file.status}</code> {file.path}</li>)}{total > files.length && <li className="muted">…and {total - files.length} more</li>}</ul>
 </>;
}

/** A pull request review this session asks to post publicly (as a comment; it never approves or requests changes). */
function ReviewSummary({approval}: {approval: Approval}) {
 const args = approval.tool_call.arguments as {repo?: string; number?: number; body?: string; comments?: {path?: string; line?: number; body?: string}[] | null};
 const comments = Array.isArray(args.comments) ? args.comments : [];
 const title = `Post review on ${args.repo}#${args.number}`;
 return <>
  <h3>{approval.status === 'pending' ? title : `${title} · ${approval.status}`}</h3>
  <p>Approving posts this review publicly on GitHub as a comment; it neither approves nor requests changes. Expires {date(approval.expires_at)}.</p>
  <pre className="agent-review-body">{args.body}</pre>
  {comments.length > 0 && <>
   <p>{comments.length} inline comment{comments.length === 1 ? '' : 's'}</p>
   <ul className="agent-review-comments">{comments.map((comment, index) => <li key={index}><code>{comment.path}:{comment.line}</code> — {comment.body}</li>)}</ul>
  </>}
 </>;
}
