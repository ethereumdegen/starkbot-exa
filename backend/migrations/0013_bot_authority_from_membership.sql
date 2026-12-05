-- Bot authority is membership of the bot's agent-context project. bot_memberships was a
-- second copy written only when a bot was created: removing or downgrading a project
-- member never reached it (nor did invitation acceptance), so a removed creator kept bot
-- admin authority and could keep enabling an account skill whose body is injected into
-- every run. Every project is exactly one bot's agent context (bot_id NOT NULL,
-- projects_one_per_bot), so every bot/skill authority check now derives from
-- project_memberships and the drifting copy is dropped. Skill owners additionally need an
-- enabled account for their skills to stay active.

-- The transaction user's (app.user_id) active role on a bot, NULL for non-members and
-- disabled accounts. Definer: the bots/bot_skills policies are evaluated in user-only
-- transactions where the tenant-isolated projects and project_memberships rows are
-- invisible. It answers only for the caller, so it discloses nothing about other users.
CREATE FUNCTION starkbot_bot_caller_role(target_bot uuid)
RETURNS text
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT m.role
 FROM projects p
 JOIN project_memberships m ON m.project_id=p.id AND m.status='active'
 JOIN users u ON u.id=m.user_id AND u.disabled_at IS NULL
 WHERE p.bot_id=target_bot AND m.user_id=nullif(current_setting('app.user_id',true),'')::uuid
$$;

ALTER POLICY bot_directory ON bots
USING(starkbot_bot_caller_role(bots.id) IS NOT NULL);
ALTER POLICY bot_skill_member_read ON bot_skills
USING(starkbot_bot_caller_role(bot_skills.bot_id) IS NOT NULL);
-- Owners write their own enablements; enabling additionally requires active non-viewer membership.
ALTER POLICY bot_skill_owner ON bot_skills
USING(EXISTS(SELECT 1 FROM account_skills s WHERE s.id=bot_skills.skill_id AND s.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid))
WITH CHECK(
    updated_by=nullif(current_setting('app.user_id',true),'')::uuid
    AND EXISTS(SELECT 1 FROM account_skills s WHERE s.id=bot_skills.skill_id AND s.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid)
    AND (NOT enabled OR starkbot_bot_caller_role(bot_skills.bot_id) IN ('admin','member'))
);

CREATE OR REPLACE FUNCTION starkbot_bots(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,color text,role text,agent_project_id uuid,agent_project_name text,agent_created_at timestamptz,agent_channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT b.id,b.name,b.color,m.role,p.id,p.name,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN project_memberships m ON m.user_id=a.user_id AND m.status='active'
 JOIN projects p ON p.id=m.project_id
 JOIN bots b ON b.id=p.bot_id
 JOIN channels c ON c.project_id=p.id AND c.is_default
 WHERE kind='session' OR a.project_id=p.id
 ORDER BY b.created_at,b.id
$$;
CREATE OR REPLACE FUNCTION starkbot_bot_authority(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(bot_id uuid,role text,agent_project_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.bot_id,m.role,p.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN projects p ON p.bot_id=target_bot
 JOIN project_memberships m ON m.project_id=p.id AND m.user_id=a.user_id AND m.status='active'
 WHERE kind='session' OR a.project_id=p.id
$$;
-- Active skills (owner still an enabled non-viewer member) for any active member, plus the
-- caller's own library with its enabled state here.
CREATE OR REPLACE FUNCTION starkbot_bot_skills(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(section text,role text,skill_id uuid,name text,description text,body text,hidden boolean,owner_id uuid,owner_name text,enabled boolean)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 WITH caller AS (
  SELECT a.user_id,m.role,p.id AS project_id
  FROM starkbot_identity_refresh(credential,kind) a
  JOIN projects p ON p.bot_id=target_bot
  JOIN project_memberships m ON m.project_id=p.id AND m.user_id=a.user_id AND m.status='active'
  WHERE kind='session' OR a.project_id=p.id
 )
 SELECT 'caller',c.role,NULL::uuid,NULL::text,NULL::text,NULL::text,NULL::boolean,c.user_id,NULL::text,NULL::boolean FROM caller c
 UNION ALL
 SELECT 'active',c.role,s.id,s.name,s.description,s.body,s.hidden,s.owner_user_id,u.display_name,true
 FROM caller c
 JOIN bot_skills bs ON bs.bot_id=target_bot AND bs.enabled
 JOIN account_skills s ON s.id=bs.skill_id
 JOIN users u ON u.id=s.owner_user_id AND u.disabled_at IS NULL
 JOIN project_memberships om ON om.project_id=c.project_id AND om.user_id=s.owner_user_id AND om.status='active' AND om.role<>'viewer'
 UNION ALL
 SELECT 'mine',c.role,s.id,s.name,s.description,NULL::text,s.hidden,s.owner_user_id,NULL::text,COALESCE(bs.enabled,false)
 FROM caller c
 JOIN account_skills s ON s.owner_user_id=c.user_id
 LEFT JOIN bot_skills bs ON bs.bot_id=target_bot AND bs.skill_id=s.id
$$;
-- Bot admins may disable (never enable or edit) any skill on their bot.
CREATE OR REPLACE FUNCTION starkbot_bot_disable_skill(credential uuid,kind text,target_bot uuid,skill uuid)
RETURNS boolean
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 SELECT a.user_id INTO actor
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN projects p ON p.bot_id=target_bot
 JOIN project_memberships m ON m.project_id=p.id AND m.user_id=a.user_id AND m.status='active' AND m.role='admin'
 WHERE kind='session' OR a.project_id=p.id;
 IF actor IS NULL THEN
  RAISE EXCEPTION 'bot admin authority required' USING ERRCODE='42501';
 END IF;
 UPDATE bot_skills SET enabled=false,updated_by=actor,updated_at=now() WHERE bot_id=target_bot AND skill_id=skill AND enabled;
 RETURN FOUND;
END $$;
-- Serializes per-bot active-name uniqueness: locks the bot row and returns the display name of the
-- owner of another active skill named skill_name on that bot (NULL when free). Members only.
CREATE OR REPLACE FUNCTION starkbot_bot_skill_conflict(target_bot uuid,skill uuid,skill_name text)
RETURNS text
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE other text;
BEGIN
 IF starkbot_bot_caller_role(target_bot) IS NULL THEN
  RAISE EXCEPTION 'bot membership required' USING ERRCODE='42501';
 END IF;
 PERFORM 1 FROM bots WHERE id=target_bot FOR UPDATE;
 SELECT u.display_name INTO other
 FROM projects p
 JOIN bot_skills bs ON bs.bot_id=p.bot_id AND bs.enabled
 JOIN account_skills s ON s.id=bs.skill_id
 JOIN users u ON u.id=s.owner_user_id AND u.disabled_at IS NULL
 JOIN project_memberships om ON om.project_id=p.id AND om.user_id=s.owner_user_id AND om.status='active' AND om.role<>'viewer'
 WHERE p.bot_id=target_bot AND s.id<>skill AND s.name=skill_name
 ORDER BY bs.updated_at,bs.id
 LIMIT 1;
 RETURN other;
END $$;
-- Runtime read of every active skill for the tenant project's bot. The runtime's project-only
-- tenant transaction has no user, so this is the only cross-owner read path; it refuses any
-- project other than the transaction's app.project_id. A skill stays active only while its
-- owner is an enabled, active non-viewer member of this project.
CREATE OR REPLACE FUNCTION starkbot_run_skills(project uuid)
RETURNS TABLE(skill_id uuid,name text,description text,body text,hidden boolean,owner_id uuid,owner_name text)
LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
BEGIN
 IF project IS NULL OR project IS DISTINCT FROM nullif(current_setting('app.project_id',true),'')::uuid THEN
  RAISE EXCEPTION 'project does not match the tenant transaction' USING ERRCODE='42501';
 END IF;
 RETURN QUERY
 SELECT s.id,s.name,s.description,s.body,s.hidden,s.owner_user_id,u.display_name
 FROM projects p
 JOIN bot_skills bs ON bs.bot_id=p.bot_id AND bs.enabled
 JOIN account_skills s ON s.id=bs.skill_id
 JOIN users u ON u.id=s.owner_user_id AND u.disabled_at IS NULL
 JOIN project_memberships om ON om.project_id=p.id AND om.user_id=s.owner_user_id AND om.status='active' AND om.role<>'viewer'
 WHERE p.id=project
 ORDER BY bs.updated_at,bs.id;
END $$;

-- Nothing reads the copy any more; its rows are either duplicates of project_memberships or
-- the stale authority this migration revokes.
DROP TABLE bot_memberships;
