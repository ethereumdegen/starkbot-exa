import { useState } from 'react';
import { Link } from 'react-router-dom';
import { errorText, native } from './transport';
import { ErrorNotice, Loading, useAction, useBotScope, useResource, useWorkspace } from './state';
import { Markdown } from './Markdown';
import { botSkillsPath, botSkillsSchema, setBotSkill } from './skillsApi';
import './Skills.css';

export function BotSkillsPage() {
  const { me } = useWorkspace();
  const { bot } = useBotScope();
  const skills = useResource(botSkillsPath(bot.id), botSkillsSchema);
  const action = useAction();
  const [confirmDisable, setConfirmDisable] = useState<string | null>(null);
  const [toggling, setToggling] = useState<Record<string, boolean>>({});
  const [toggleErrors, setToggleErrors] = useState<Record<string, string>>({});
  const data = skills.data;
  const toggle = async (skillId: string, enabled: boolean) => {
    setToggling(value => ({ ...value, [skillId]: true }));
    setToggleErrors(({ [skillId]: _, ...rest }) => rest);
    try { await setBotSkill(bot.id, skillId, enabled); await skills.refresh(); }
    catch (reason) { setToggleErrors(value => ({ ...value, [skillId]: errorText(reason) })); }
    finally { setToggling(({ [skillId]: _, ...rest }) => rest); }
  };
  const disable = (skillId: string) => action.run(async () => { await setBotSkill(bot.id, skillId, false); setConfirmDisable(null); await skills.refresh(); });

  return <main className="workspace page skills-page">
    <header className="skills-header"><div><div className="eyebrow"><span className="bot-dot" style={{ backgroundColor: bot.color }} aria-hidden="true" /> {bot.name}</div><h1>Bot skills</h1><p>Skills members have enabled on this bot. The agent lists them in every session of this bot and loads one when a task matches; invoke one directly with <code>/skill:name</code>.</p></div><div className="skills-mark" aria-hidden="true">✦</div></header>
    <ErrorNotice message={skills.error || action.error} /><Loading loading={skills.loading} />
    {data && <div className="skills-layout">
      <section className="skill-list" aria-label="Active skills">
        <div className="section-heading"><div><h2>Active on this bot</h2><p className="muted">{data.active.length} skill{data.active.length === 1 ? '' : 's'}</p></div></div>
        {data.active.map(skill => {
          const mine = skill.owner_id === me.user.id;
          return <article className="skill-card" key={skill.skill_id}>
            <div className="skill-card-head">
              <div className="skill-card-title"><strong>/{skill.name}</strong>{skill.hidden && <span className="badge">Hidden</span>}</div>
              {!mine && data.can_disable_others && <div className="skill-card-actions">{confirmDisable === skill.skill_id
                ? <><button type="button" className="danger" disabled={action.busy} onClick={() => void disable(skill.skill_id)}>Confirm disable</button><button type="button" disabled={action.busy} onClick={() => setConfirmDisable(null)}>Cancel</button></>
                : <button type="button" className="danger" disabled={action.busy} onClick={() => setConfirmDisable(skill.skill_id)}>Disable</button>}</div>}
            </div>
            <p className="skill-description">{skill.description}</p>
            <span className="muted skill-updated">By {mine ? 'you' : skill.owner_name}</span>
            {confirmDisable === skill.skill_id && <p className="notice" role="status">Only {skill.owner_name} can enable it again.</p>}
            <details className="skill-body-details"><summary>Show instructions</summary><div className="skill-preview"><Markdown text={skill.body} /></div></details>
          </article>;
        })}
        {!data.active.length && <div className="inline-empty"><strong>No skills enabled.</strong><span>{data.can_enable ? 'Enable one of your skills to share it with this bot.' : 'Members can enable skills from their library.'}</span></div>}
      </section>
      <section className="skill-editor" aria-label="Your skills">
        <div><div className="eyebrow">Your library</div><h2>Your skills</h2><p className="muted">Manage content in your <Link to="/skills">skill library</Link>.</p></div>
        {data.can_enable && !native ? <>
          {data.mine.map(skill => <div className="skill-bot-row" key={skill.skill_id}>
            <label className="check"><input type="checkbox" checked={skill.enabled} disabled={!!toggling[skill.skill_id]} onChange={event => void toggle(skill.skill_id, event.target.checked)} /><span className="skill-bot-name">/{skill.name}</span><span className="muted skill-own-description">{skill.description}</span></label>
            {toggleErrors[skill.skill_id] && <p className="skill-inline-error" role="alert">{toggleErrors[skill.skill_id]}</p>}
          </div>)}
          {!data.mine.length && <p className="muted">You have no skills yet. <Link to="/skills">Create one</Link>.</p>}
          <p className="skill-disclosure">Enabling a skill shares its full instructions with everyone who uses {bot.name}: the agent loads them into shared transcripts.</p>
        </> : <p className="notice">{native ? 'Enable and disable skills in a browser signed in to this workspace.' : 'You have read-only access to this bot. Members and admins can enable their own skills here.'}</p>}
      </section>
    </div>}
  </main>;
}
