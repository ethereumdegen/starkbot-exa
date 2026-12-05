import { useEffect, useState } from 'react';
import { Link, useParams } from 'react-router-dom';
import { date, evalRunListSchema, evalRunSchema, pretty, type EvalAttempt, type EvalCase, type EvalQuestion, type EvalRun, type EvalStatus } from './models';
import { Markdown } from './Markdown';
import { ErrorNotice, Loading, useProjectScope, useResource } from './state';
import './Evals.css';

const POLL_MS = 5000;

/** Re-fetches every few seconds while a run is still uploading attempts. */
function usePolling(active: boolean, refresh: () => Promise<void>) {
  useEffect(() => {
    if (!active) return;
    const timer = window.setInterval(() => { void refresh().catch(() => {}); }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [active, refresh]);
}

const tokens = (value?: number | null) => (value ?? 0).toLocaleString();
const fixed = (value?: number | null) => value == null ? '—' : value.toFixed(2);
const signed = (value: number, format: (value: number) => string) => `${value > 0 ? '+' : value < 0 ? '−' : '±'}${format(Math.abs(value))}`;
function duration(ms?: number | null) {
  if (ms == null) return '';
  const seconds = ms / 1000;
  return seconds < 60 ? `${seconds.toFixed(1)} s` : `${Math.floor(seconds / 60)}m ${Math.round(seconds % 60)}s`;
}
function caseState(item: EvalCase, running: boolean): 'passed' | 'failed' | 'pending' {
  if (item.passed === true) return 'passed';
  if (item.passed === false) return 'failed';
  return running ? 'pending' : 'failed';
}

function StatusBadge({ status, title }: { status: EvalStatus | 'pending'; title?: string | null }) {
  const label = { running: 'Running', passed: 'Passed', failed: 'Failed', error: 'Error', abandoned: 'Abandoned', pending: 'Pending' }[status];
  return <span className={`eval-status eval-status-${status}`} title={title ?? undefined}>{status === 'running' && <span className="eval-pulse" aria-hidden="true" />}{label}</span>;
}

function FlaskMark({ className }: { className: string }) {
  return <div className={className} aria-hidden="true"><svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" focusable="false"><path d="M9 3h6 M10 3v6l-5 9a2 2 0 0 0 1.7 3h10.6a2 2 0 0 0 1.7-3l-5-9V3 M7.5 14h9" /></svg></div>;
}

export function EvalsPage() {
  const { evalId } = useParams();
  return evalId ? <EvalDetail id={evalId} /> : <EvalList />;
}

function EvalList() {
  const { base, root } = useProjectScope();
  const runs = useResource(`${base}/eval-runs?limit=100`, evalRunListSchema);
  usePolling(!!runs.data?.some(run => run.status === 'running'), runs.refresh);
  return <main className="workspace project-picker evals-page">
    <header className="evals-header"><div><div className="eyebrow">Quality</div><h1>Evals</h1><p>Suites run against this bot's Agent Chat. Each case links to the real transcripts, with every Jev question's measured value and pass rule.</p></div><FlaskMark className="evals-mark" /></header>
    <ErrorNotice message={runs.error} /><Loading loading={runs.loading} />
    {runs.data && !runs.data.length && <EmptyState keys={`${root}/keys`} />}
    {!!runs.data?.length && <section className="eval-list" aria-label="Eval runs">
      <div className="eval-row eval-row-head" aria-hidden="true"><span>Suite</span><span>Started</span><span>Status</span><span>Passed</span><span>Score</span><span>Jev tokens</span></div>
      {runs.data.map(run => {
        const totals = run.totals;
        // Running and abandoned runs only have progress totals, never a verdict.
        const partial = run.status === 'running' || run.status === 'abandoned';
        const jev = (run.jev_usage?.input_tokens ?? 0) + (run.jev_usage?.output_tokens ?? 0);
        return <Link key={run.id} className="eval-row" to={`${root}/evals/${run.id}`}>
          <strong className="eval-row-suite">{run.suite}</strong>
          <span className="eval-row-date" title={date(run.created_at)}>{date(run.created_at)}</span>
          <span><StatusBadge status={run.status} title={run.reason} /></span>
          <span className="eval-row-metric"><small>{partial ? 'Progress' : 'Passed'}</small>{partial ? `${totals?.attempts ?? 0}/${totals?.planned_attempts ?? '?'} attempts` : `${totals?.passed ?? 0}/${totals?.cases ?? 0}`}</span>
          <span className="eval-row-metric"><small>Score</small>{fixed(totals?.score)}</span>
          <span className="eval-row-metric"><small>Jev tokens</small>{tokens(jev)}</span>
          {run.status === 'abandoned' && <small className="eval-row-reason">Last heard from {date(run.updated_at)}: {run.reason}</small>}
        </Link>;
      })}
    </section>}
  </main>;
}

function EmptyState({ keys }: { keys: string }) {
  return <section className="eval-empty">
    <FlaskMark className="eval-empty-mark" />
    <div><h2>No eval runs yet</h2><p className="muted">Run a JSON suite against this bot from a checkout of starkbot-exa. Progress shows up here live, attempt by attempt.</p>
      <ol>
        <li>Create a <strong>control</strong> key on the <Link to={keys}>API keys</Link> page and export it as <code>STARKBOT_API_KEY</code>.</li>
        <li>Validate the suite offline: <code>cargo run -p starkbot-evals -- check &lt;suite.json&gt;</code></li>
        <li>Run it: <code>cargo run -p starkbot-evals -- suite &lt;suite.json&gt; --live --output DIR</code></li>
      </ol>
      <p className="muted">Add <code>--no-upload</code> to keep results local only.</p>
    </div>
  </section>;
}

function EvalDetail({ id }: { id: string }) {
  const { base, root } = useProjectScope();
  const run = useResource(`${base}/eval-runs/${encodeURIComponent(id)}`, evalRunSchema);
  usePolling(run.data?.status === 'running', run.refresh);
  const data = run.data;
  return <main className="workspace project-picker evals-page">
    <Link className="eval-back" to={`${root}/evals`}>← All eval runs</Link>
    <ErrorNotice message={run.error} /><Loading loading={run.loading} />
    {data && <RunReport run={data} root={root} />}
  </main>;
}

function RunReport({ run, root }: { run: EvalRun; root: string }) {
  const { results } = run;
  const running = run.status === 'running';
  const abandoned = run.status === 'abandoned';
  const partial = running || abandoned;
  const totals = results.totals;
  const agent = results.agent_usage;
  const jev = results.jev_usage;
  return <>
    <header className="eval-detail-header">
      <div><div className="eyebrow">Eval run</div><h1>{run.suite}</h1>
        <p className="muted">Started {date(run.created_at)}{run.updated_at !== run.created_at && <> · {abandoned ? 'last heard from' : 'updated'} {date(run.updated_at)}</>}{running && <> · refreshes every {POLL_MS / 1000} s</>}</p></div>
      <StatusBadge status={run.status} />
    </header>
    {abandoned && <div className="notice eval-abandoned-notice" role="status"><strong>Abandoned:</strong> {run.reason ?? 'the harness stopped reporting.'}</div>}
    <ErrorNotice message={results.error ? `Harness error: ${results.error}` : undefined} />
    <dl className="eval-stats">
      <div><dt>Cases passed</dt><dd>{partial ? '—' : `${totals.passed ?? 0}/${totals.cases ?? 0}`}{!partial && totals.pass_rate != null && <small>{Math.round(totals.pass_rate * 100)}% pass rate</small>}</dd></div>
      {partial && <div><dt>Attempts</dt><dd>{totals.attempts ?? 0}/{totals.planned_attempts ?? '?'}</dd></div>}
    </dl>
    {results.baseline && <section className="eval-baseline" aria-label="Baseline comparison">
      <h2>Against baseline</h2>
      <div className="eval-baseline-deltas">
        {results.baseline.score_delta != null && <span className={results.baseline.score_delta < 0 ? 'eval-bad' : 'eval-good'}>Score {signed(results.baseline.score_delta, value => value.toFixed(2))}</span>}
        {results.baseline.pass_rate_delta != null && <span className={results.baseline.pass_rate_delta < 0 ? 'eval-bad' : 'eval-good'}>Pass rate {signed(results.baseline.pass_rate_delta, value => `${Math.round(value * 100)} pts`)}</span>}
      </div>
      {([['Regressions', results.baseline.regressions, 'eval-bad'], ['Newly passing', results.baseline.newly_passing, 'eval-good'], ['Added', results.baseline.added, ''], ['Removed', results.baseline.removed, '']] as const).map(([label, ids, tone]) => ids.length ? <p key={label} className={tone}><strong>{label}:</strong> {ids.join(', ')}</p> : null)}
    </section>}
    <section className="eval-cases" aria-label="Cases">
      {results.cases.map(item => <CaseCard key={item.id} item={item} running={running} root={root} />)}
    </section>
  </>;
}

function CaseCard({ item, running, root }: { item: EvalCase; running: boolean; root: string }) {
  const state = caseState(item, running);
  return <article className={`eval-case eval-case-${state}`}>
    <header className="eval-case-head">
      <div className="eval-case-title"><StatusBadge status={state} /><h2>{item.id}</h2></div>
      <div className="eval-case-meta">{item.score != null && <span>Score {fixed(item.score)}</span>}{item.consensus && <span>{item.consensus.passed != null ? `${item.consensus.passed}/${item.consensus.runs} runs passed` : `${item.consensus.runs} ${item.consensus.runs === 1 ? 'run' : 'runs'}`} · {item.consensus.required} required</span>}</div>
    </header>
    {item.prompt && <p className="eval-prompt">{item.prompt}</p>}
    {item.error && <p className="eval-case-error">{item.error}</p>}
    {!!item.failed_assertions.length && <ul className="eval-assertions">{item.failed_assertions.map((assertion, index) => <li key={index}><strong>{assertion.description}</strong>{assertion.message && <> — {assertion.message}</>}</li>)}</ul>}
    {item.reference && <details className="eval-reference"><summary>Ground truth reference</summary><pre>{item.reference}</pre></details>}
    {item.attempts.length ? item.attempts.map(attempt => <AttemptView key={attempt.attempt} attempt={attempt} root={root} />) : <p className="muted eval-waiting">{running ? 'Waiting for the first attempt…' : 'No attempts recorded.'}</p>}
  </article>;
}

function AttemptView({ attempt, root }: { attempt: EvalAttempt; root: string }) {
  const usage = attempt.usage;
  return <section className="eval-attempt" aria-label={`Attempt ${attempt.attempt}`}>
    <header className="eval-attempt-head">
      <h3>Attempt {attempt.attempt}</h3>
      <span className="muted">{[duration(attempt.duration_ms), usage && `${tokens(usage.input_tokens)} in · ${tokens(usage.output_tokens)} out`].filter(Boolean).join(' · ')}</span>
      {attempt.session_id && <Link className="button eval-transcript" to={`${root}/agent/${attempt.session_id}`}>Open transcript <span aria-hidden="true">→</span></Link>}
    </header>
    {!!attempt.runs.length && <div className="eval-chips" aria-label="Runs">{attempt.runs.map(run => <span key={run.run_id} className={`badge eval-run-${run.status}`} title={run.error || run.run_id}>run {run.status}</span>)}</div>}
    {attempt.error && <p className="eval-case-error">{attempt.error}</p>}
    {attempt.final_text ? <div className="eval-answer"><Markdown text={attempt.final_text} /></div> : !attempt.error && <p className="muted">No final answer.</p>}
    {!!attempt.tools_called.length && <div className="eval-chips" aria-label="Tools called"><small>Tools</small>{attempt.tools_called.map((tool, index) => <code key={index}>{tool}</code>)}</div>}
    {!!attempt.approvals.length && <div className="eval-chips" aria-label="Approvals"><small>Approvals</small>{attempt.approvals.map((approval, index) => <span key={index} className={`badge eval-decision-${approval.decision || 'unknown'}`}>{approval.tool || 'tool'} → {approval.decision || 'unknown'}</span>)}</div>}
    {!!attempt.notes.length && <ul className="eval-notes">{attempt.notes.map((note, index) => <li key={index}>{note}</li>)}</ul>}
    {attempt.judge_error && <p className="eval-case-error">{attempt.judge_error}</p>}
    {attempt.judgment && <JevTable judgment={attempt.judgment} />}
  </section>;
}

function JevTable({ judgment }: { judgment: NonNullable<EvalAttempt['judgment']> }) {
  return <div className="eval-jev">
    <div className="eval-jev-head"><strong>Jev</strong><span className="muted">{judgment.model} · {judgment.questions.filter(question => question.passed).length}/{judgment.questions.length} questions · {tokens(judgment.input_tokens + judgment.output_tokens)} tokens</span></div>
    <div className="eval-table-scroll"><table>
      <thead><tr><th scope="col">Question</th><th scope="col">Kind</th><th scope="col">Value</th><th scope="col">Rule</th><th scope="col">Result</th></tr></thead>
      <tbody>{judgment.questions.map(question => <QuestionRow key={question.id} question={question} />)}</tbody>
    </table></div>
  </div>;
}

function QuestionRow({ question }: { question: EvalQuestion }) {
  const [open, setOpen] = useState(false);
  const value = Math.min(1, Math.max(0, question.value));
  return <>
    <tr>
      <th scope="row"><button className="eval-question-toggle" aria-expanded={open} onClick={() => setOpen(current => !current)}><span aria-hidden="true">{open ? '▾' : '▸'}</span>{question.id}</button></th>
      <td>{question.kind}</td>
      <td><span className="eval-value"><span className="eval-bar" aria-hidden="true"><span className={question.passed ? 'eval-bar-pass' : 'eval-bar-fail'} style={{ width: `${value * 100}%` }} /></span><span>{question.value.toFixed(2)}</span></span></td>
      <td><code>{question.requirement}</code></td>
      <td><span className={question.passed ? 'eval-good' : 'eval-bad'}>{question.passed ? 'pass' : 'fail'}</span></td>
    </tr>
    {open && <tr className="eval-answer-row"><td colSpan={5}><Answer answer={question.answer} /></td></tr>}
  </>;
}

/** Jev's raw answer: probability bars for choices and score levels (with the scale's legend). */
function Answer({ answer }: { answer: unknown }) {
  const record = answer && typeof answer === 'object' ? answer as Record<string, unknown> : {};
  const probabilities = record.probabilities && typeof record.probabilities === 'object' ? Object.entries(record.probabilities as Record<string, unknown>).filter((entry): entry is [string, number] => typeof entry[1] === 'number') : [];
  const legend = record.legend && typeof record.legend === 'object' ? record.legend as Record<string, unknown> : {};
  return <div className="eval-raw-answer">
    {typeof record.noul === 'number' && <p>Yes-probability (noul): <strong>{record.noul.toFixed(2)}</strong></p>}
    {typeof record.choice === 'string' && <p>Choice: <strong>{record.choice}</strong></p>}
    {typeof record.score === 'number' && <p>Score: <strong>{record.score.toFixed(2)}</strong></p>}
    {typeof record.confidence === 'number' && <p>Confidence: <strong>{record.confidence.toFixed(2)}</strong></p>}
    {!!probabilities.length && <ul className="eval-probabilities">{probabilities.map(([option, probability]) => <li key={option}><span className="eval-option">{option}{typeof legend[option] === 'string' && <small>{String(legend[option])}</small>}</span><span className="eval-bar" aria-hidden="true"><span className="eval-bar-neutral" style={{ width: `${Math.min(1, Math.max(0, probability)) * 100}%` }} /></span><span>{probability.toFixed(2)}</span></li>)}</ul>}
    <details><summary>Raw JSON</summary><pre>{pretty(answer)}</pre></details>
  </div>;
}
