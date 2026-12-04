import type { ReactNode } from 'react';
import type { Approval, ApprovalResolution, Plan, TodoPhase, TodoState } from './models';
import { TodoPanel } from './AgentTodo';
import { PlanReviewPanel, PlansHistory } from './PlanReview';
import { ErrorNotice, useDialogFocus } from './state';

export type PanelTab = 'todo' | 'review' | 'plans' | 'evidence';
const titles: Record<PanelTab, string> = {todo: 'Todo list', review: 'Plan review', plans: 'Plans', evidence: 'Remote evidence'};

/** Right-docked session panel (todo, pending plan review, plan history, remote evidence); a full-screen dialog on mobile. */
export function AgentSidePanel({tab, setTab, close, mobile, todo, todoError, plans, review, selectedPlan, selectPlan, canWrite, runActive, saveTodo, resolve, evidence}: {
 tab: PanelTab; setTab: (tab: PanelTab) => void; close: () => void; mobile: boolean;
 todo?: TodoState; todoError: string; plans: Plan[]; review?: Approval; selectedPlan?: string; selectPlan: (id?: string) => void;
 canWrite: boolean; runActive: boolean; saveTodo: (phases: TodoPhase[], revision: number) => Promise<void>; resolve: (approval: Approval, resolution: ApprovalResolution) => Promise<void>;
 evidence: ReactNode;
}) {
 const panel = useDialogFocus(mobile, close, tab === 'evidence' ? 'agent-evidence-toggle' : 'agent-panel-toggle');
 const tabs: PanelTab[] = ['todo', ...(review ? ['review' as const] : []), ...(plans.length ? ['plans' as const] : []), 'evidence'];
 return <aside id="agent-side-panel" ref={panel} className="side-panel agent-side-panel" role={mobile ? 'dialog' : 'complementary'} aria-modal={mobile ? true : undefined} aria-labelledby="agent-side-panel-heading" tabIndex={-1}>
  <header className="side-panel-header"><div><span className="side-panel-eyebrow">This session</span><h2 id="agent-side-panel-heading">{titles[tab]}</h2></div><button type="button" onClick={close} aria-label="Close session panel">×</button></header>
  <div className="side-panel-content">
   <div className="segmented agent-panel-tabs" role="group" aria-label="Session panel views">{tabs.map(item => <button key={item} type="button" aria-pressed={tab === item} onClick={() => setTab(item)}>{titles[item]}{item === 'review' && <span className="agent-panel-dot" aria-label="needs review"/>}</button>)}</div>
   {tab === 'todo' && <><ErrorNotice message={todoError}/><TodoPanel todo={todo} canWrite={canWrite} runActive={runActive} save={saveTodo}/></>}
   {tab === 'review' && review && <PlanReviewPanel approval={review} canWrite={canWrite} resolve={resolve}/>}
   {tab === 'plans' && <PlansHistory plans={plans} selected={selectedPlan} select={selectPlan}/>}
   {tab === 'evidence' && evidence}
  </div>
 </aside>;
}
