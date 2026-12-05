import { useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { api, errorText, native } from './transport';
import { botListSchema } from './models';
import { API, ErrorNotice, Loading, useAction, useResource, useWorkspace } from './state';
import { Markdown } from './Markdown';
import { accountSkillListSchema, accountSkillsPath, createSkill, deleteSkill, draftProblem, isConflict, setBotSkill, skillDescriptionLimit, skillNamePattern, updateSkill, type AccountSkill, type SkillDraft } from './skillsApi';
import './Skills.css';

const emptyDraft: SkillDraft = { name: '', description: '', body: '', hidden: false };

export function SkillsPage() {
  const { me } = useWorkspace();
  // Enabling needs the member role; a viewer's skills stay inactive everywhere.
  const viewer = me.user.role === 'viewer';
  const skills = useResource(native ? null : accountSkillsPath, accountSkillListSchema);
  const bots = useResource(`${API}/bots`, botListSchema);
  const action = useAction();
  const editor = useAction();
  const editorRef = useRef<HTMLFormElement>(null);
  const [editing, setEditing] = useState<{ id: string; base: string } | null>(null);
  const [draft, setDraft] = useState<SkillDraft>(emptyDraft);
  const [touched, setTouched] = useState(false);
  const [preview, setPreview] = useState(false);
  const [stale, setStale] = useState<AccountSkill | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [toggling, setToggling] = useState<Record<string, boolean>>({});
  const [toggleErrors, setToggleErrors] = useState<Record<string, string>>({});
  const problem = draftProblem(draft);
  const nameInvalid = !!draft.name && !skillNamePattern.test(draft.name);

  const reset = () => { setEditing(null); setDraft(emptyDraft); setTouched(false); setPreview(false); setStale(null); editor.setError(''); };
  const edit = (skill: AccountSkill) => {
    setEditing({ id: skill.id, base: skill.updated_at });
    setDraft({ name: skill.name, description: skill.description, body: skill.body, hidden: skill.hidden });
    setTouched(false); setPreview(false); setStale(null); editor.setError('');
    editorRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' });
  };
  const save = () => editor.run(async () => {
    const payload = { ...draft, name: draft.name.trim() };
    if (!editing) { await createSkill(payload); reset(); await skills.refresh(); return; }
    try { await updateSkill(editing.id, payload, editing.base); }
    catch (reason) {
      if (!isConflict(reason)) throw reason;
      const latest = await api(accountSkillsPath, 'GET', undefined, undefined, accountSkillListSchema);
      skills.setData(latest);
      const current = latest.find(skill => skill.id === editing.id);
      if (!current) { reset(); throw new Error('This skill was deleted in another session.'); }
      if (current.updated_at !== editing.base) { setStale(current); return; }
      throw reason;
    }
    reset(); await skills.refresh();
  });
  const toggle = async (skill: AccountSkill, botId: string, enabled: boolean) => {
    const key = `${skill.id}:${botId}`;
    setToggling(value => ({ ...value, [key]: true }));
    setToggleErrors(({ [key]: _, ...rest }) => rest);
    try { await setBotSkill(botId, skill.id, enabled); await skills.refresh(); }
    catch (reason) { setToggleErrors(value => ({ ...value, [key]: errorText(reason) })); }
    finally { setToggling(({ [key]: _, ...rest }) => rest); }
  };
  const remove = (skill: AccountSkill) => action.run(async () => {
    await deleteSkill(skill.id);
    setConfirmDelete(null);
    if (editing?.id === skill.id) reset();
    await skills.refresh();
  });

  if (native) return <main className="workspace page skills-page"><h1>Skill library</h1><p className="notice">Manage your skill library in a browser signed in to this workspace. API keys cannot read or change account skills.</p></main>;
  return <main className="workspace page skills-page">
    <header className="skills-header"><div><div className="eyebrow">Your account library</div><h1>Skills</h1><p>Write reusable instructions once, then enable them on the bots where you work. The agent lists enabled skills and loads one when a task matches; anyone can invoke one with <code>/skill:name</code>.</p></div><div className="skills-mark" aria-hidden="true">✦</div></header>
    <ErrorNotice message={skills.error || bots.error || action.error} /><Loading loading={skills.loading} />
    <div className="skills-layout">
      <section className="skill-list" aria-label="Your skills">
        <div className="section-heading"><div><h2>Your skills</h2><p className="muted">{skills.data?.length || 0} skill{skills.data?.length === 1 ? '' : 's'} · private until enabled on a bot</p></div>{editing && <button type="button" onClick={reset}>New skill</button>}</div>
        {skills.data?.map(skill => <article className={`skill-card${editing?.id === skill.id ? ' editing' : ''}`} key={skill.id}>
          <div className="skill-card-head">
            <div className="skill-card-title"><strong>/{skill.name}</strong>{skill.hidden && <span className="badge">Hidden</span>}</div>
            <div className="skill-card-actions">
              <button type="button" disabled={action.busy} onClick={() => edit(skill)}>Edit</button>
              {confirmDelete === skill.id
                ? <><button type="button" className="danger" disabled={action.busy} onClick={() => void remove(skill)}>Confirm delete</button><button type="button" disabled={action.busy} onClick={() => setConfirmDelete(null)}>Cancel</button></>
                : <button type="button" className="danger" disabled={action.busy} onClick={() => setConfirmDelete(skill.id)}>Delete</button>}
            </div>
          </div>
          <p className="skill-description">{skill.description}</p>
          <span className="muted skill-updated">Updated {new Date(skill.updated_at).toLocaleString()}</span>
          {confirmDelete === skill.id && <p className="notice error" role="alert">Deleting removes this skill from every bot it is enabled on. This cannot be undone.</p>}
          <fieldset className="skill-bots">
            <legend>Enabled on bots</legend>
            {bots.data?.bots.map(bot => {
              const key = `${skill.id}:${bot.id}`;
              const enabled = skill.enabled_bot_ids.includes(bot.id);
              return <div className="skill-bot-row" key={bot.id}>
                <label className="check"><input type="checkbox" checked={enabled} disabled={viewer || !!toggling[key]} onChange={event => void toggle(skill, bot.id, event.target.checked)} /><span className="bot-dot" style={{ backgroundColor: bot.color }} aria-hidden="true" /><span className="skill-bot-name">{bot.name}</span>{viewer && <span className="muted">{enabled ? 'Inactive while you are a viewer' : 'Viewers cannot enable skills'}</span>}</label>
                {toggleErrors[key] && <p className="skill-inline-error" role="alert">{toggleErrors[key]}</p>}
              </div>;
            })}
            {bots.data && !bots.data.bots.length && <p className="muted">There are no bots yet. <Link to="/bots">Create one</Link>.</p>}
            <p className="skill-disclosure">Enabling a skill shares its full instructions with every member of that bot: the agent loads them into shared transcripts.</p>
          </fieldset>
        </article>)}
        {!skills.loading && !skills.error && !skills.data?.length && <div className="inline-empty"><strong>No skills yet.</strong><span>Create one with the form to teach your bots a repeatable workflow.</span></div>}
      </section>
      <form ref={editorRef} className="skill-editor" onSubmit={event => { event.preventDefault(); setTouched(true); if (!problem) void save(); }}>
        <div><div className="eyebrow">{editing ? 'Edit skill' : 'New skill'}</div><h2>{editing ? `/${draft.name || '…'}` : 'Write a skill'}</h2><p className="muted">Name and description are shown to the agent; the instructions load on demand.</p></div>
        {stale && <div className="notice error skill-stale" role="alert">
          <strong>This skill changed elsewhere</strong> (updated {new Date(stale.updated_at).toLocaleString()}). Your edits were not saved.
          <div className="inline-actions"><button type="button" onClick={() => { setDraft({ name: stale.name, description: stale.description, body: stale.body, hidden: stale.hidden }); setEditing({ id: stale.id, base: stale.updated_at }); setStale(null); }}>Load latest version</button><button type="button" onClick={() => { setEditing({ id: stale.id, base: stale.updated_at }); setStale(null); }}>Keep my edits</button></div>
          <span className="muted">Keeping your edits and saving again will overwrite the newer version.</span>
        </div>}
        <ErrorNotice message={editor.error} />
        <fieldset disabled={editor.busy}>
          <label>Name<input required maxLength={64} autoCapitalize="none" autoCorrect="off" spellCheck={false} value={draft.name} onChange={event => setDraft({ ...draft, name: event.target.value.toLowerCase() })} placeholder="release-checklist" aria-invalid={nameInvalid} /></label>
          {nameInvalid && <p className="skill-inline-error">Use lowercase letters, digits, and hyphens; start with a letter or digit.</p>}
          <label>Description<textarea required rows={3} maxLength={skillDescriptionLimit} value={draft.description} onChange={event => setDraft({ ...draft, description: event.target.value })} placeholder="When the agent should use this skill" /><span className="skill-counter">{draft.description.length}/{skillDescriptionLimit}</span></label>
          <div className="skill-body-field">
            <div className="skill-body-head"><span id="skill-body-label">Instructions (Markdown)</span><div className="skill-tabs" role="group" aria-label="Instructions view"><button type="button" aria-pressed={!preview} className={preview ? '' : 'selected'} onClick={() => setPreview(false)}>Write</button><button type="button" aria-pressed={preview} className={preview ? 'selected' : ''} onClick={() => setPreview(true)}>Preview</button></div></div>
            {preview
              ? <div className="skill-preview">{draft.body.trim() ? <Markdown text={draft.body} /> : <p className="muted">Nothing to preview yet.</p>}</div>
              : <textarea aria-labelledby="skill-body-label" rows={14} value={draft.body} onChange={event => setDraft({ ...draft, body: event.target.value })} placeholder={'# Steps\n1. …'} />}
          </div>
          <label className="check"><input type="checkbox" checked={draft.hidden} onChange={event => setDraft({ ...draft, hidden: event.target.checked })} />Hide from the agent's skill list (still invokable with /skill:name)</label>
        </fieldset>
        {touched && problem && <p className="skill-inline-error" role="alert">{problem}</p>}
        <div className="inline-actions"><button className="primary" disabled={editor.busy || !!stale}>{editing ? 'Save changes' : 'Create skill'}</button>{(editing || draft !== emptyDraft) && <button type="button" disabled={editor.busy} onClick={reset}>{editing ? 'Cancel' : 'Clear'}</button>}</div>
      </form>
    </div>
  </main>;
}
