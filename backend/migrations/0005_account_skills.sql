-- Account-owned skills enabled per bot (same ownership model as the Secrets Store).
-- A skill is active on a bot iff bot_skills.enabled AND its owner is an active non-viewer member.
CREATE TABLE account_skills (
    id uuid PRIMARY KEY,
    owner_user_id uuid NOT NULL REFERENCES users(id),
    name text NOT NULL CHECK(name ~ '^[a-z0-9][a-z0-9-]{0,63}$'),
    description text NOT NULL CHECK(char_length(description) BETWEEN 1 AND 1024),
    body text NOT NULL CHECK(octet_length(body) BETWEEN 1 AND 65536),
    hidden boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(owner_user_id,name)
);
CREATE TABLE bot_skills (
    id uuid PRIMARY KEY,
    bot_id uuid NOT NULL REFERENCES bots(id),
    skill_id uuid NOT NULL REFERENCES account_skills(id) ON DELETE CASCADE,
    enabled boolean NOT NULL,
    updated_by uuid NOT NULL REFERENCES users(id),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(bot_id,skill_id)
);
CREATE INDEX bot_skills_enabled ON bot_skills(bot_id) WHERE enabled;
CREATE INDEX bot_skills_skill ON bot_skills(skill_id);

-- `/skill:<name>` invocations queued with steering/pending input reach the persisted user message.
ALTER TABLE steering ADD COLUMN invoke_skill text CHECK(invoke_skill ~ '^(repo/)?[a-z0-9][a-z0-9-]{0,63}$');
ALTER TABLE pending_inputs ADD COLUMN invoke_skill text CHECK(invoke_skill ~ '^(repo/)?[a-z0-9][a-z0-9-]{0,63}$');

ALTER TABLE account_skills ENABLE ROW LEVEL SECURITY;
ALTER TABLE bot_skills ENABLE ROW LEVEL SECURITY;
CREATE POLICY skill_owner ON account_skills
USING(owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid)
WITH CHECK(owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid);
CREATE POLICY bot_skill_member_read ON bot_skills FOR SELECT
USING(EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=bot_skills.bot_id AND m.user_id=nullif(current_setting('app.user_id',true),'')::uuid AND m.status='active'));
-- Owners write their own enablements; enabling additionally requires active non-viewer membership.
-- Admin disables of others' skills go through starkbot_bot_disable_skill.
CREATE POLICY bot_skill_owner ON bot_skills
USING(EXISTS(SELECT 1 FROM account_skills s WHERE s.id=bot_skills.skill_id AND s.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid))
WITH CHECK(
    updated_by=nullif(current_setting('app.user_id',true),'')::uuid
    AND EXISTS(SELECT 1 FROM account_skills s WHERE s.id=bot_skills.skill_id AND s.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid)
    AND (NOT enabled OR EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=bot_skills.bot_id AND m.user_id=nullif(current_setting('app.user_id',true),'')::uuid AND m.status='active' AND m.role<>'viewer'))
);

-- Active skills on a bot for any active member, plus the caller's own library with its enabled state here.
CREATE FUNCTION starkbot_bot_skills(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(section text,role text,skill_id uuid,name text,description text,body text,hidden boolean,owner_id uuid,owner_name text,enabled boolean)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 WITH caller AS (
  SELECT a.user_id,bm.role
  FROM starkbot_identity_refresh(credential,kind) a
  JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active'
  JOIN projects p ON p.bot_id=target_bot AND p.is_agent_context
  WHERE kind='session' OR a.project_id=p.id
 )
 SELECT 'caller',c.role,NULL::uuid,NULL::text,NULL::text,NULL::text,NULL::boolean,c.user_id,NULL::text,NULL::boolean FROM caller c
 UNION ALL
 SELECT 'active',c.role,s.id,s.name,s.description,s.body,s.hidden,s.owner_user_id,u.display_name,true
 FROM caller c
 JOIN bot_skills bs ON bs.bot_id=target_bot AND bs.enabled
 JOIN account_skills s ON s.id=bs.skill_id
 JOIN users u ON u.id=s.owner_user_id
 WHERE EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=target_bot AND m.user_id=s.owner_user_id AND m.status='active' AND m.role<>'viewer')
 UNION ALL
 SELECT 'mine',c.role,s.id,s.name,s.description,NULL::text,s.hidden,s.owner_user_id,NULL::text,COALESCE(bs.enabled,false)
 FROM caller c
 JOIN account_skills s ON s.owner_user_id=c.user_id
 LEFT JOIN bot_skills bs ON bs.bot_id=target_bot AND bs.skill_id=s.id
$$;

-- Bot admins may disable (never enable or edit) any skill on their bot.
CREATE FUNCTION starkbot_bot_disable_skill(credential uuid,kind text,target_bot uuid,skill uuid)
RETURNS boolean
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 SELECT a.user_id INTO actor
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active' AND bm.role='admin'
 JOIN projects p ON p.bot_id=target_bot AND p.is_agent_context
 WHERE kind='session' OR a.project_id=p.id;
 IF actor IS NULL THEN
  RAISE EXCEPTION 'bot admin authority required' USING ERRCODE='42501';
 END IF;
 UPDATE bot_skills SET enabled=false,updated_by=actor,updated_at=now() WHERE bot_id=target_bot AND skill_id=skill AND enabled;
 RETURN FOUND;
END $$;

-- Serializes per-bot active-name uniqueness: locks the bot row and returns the display name of the
-- owner of another active skill named skill_name on that bot (NULL when free). Members only.
CREATE FUNCTION starkbot_bot_skill_conflict(target_bot uuid,skill uuid,skill_name text)
RETURNS text
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE caller uuid := nullif(current_setting('app.user_id',true),'')::uuid; other text;
BEGIN
 IF caller IS NULL OR NOT EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=target_bot AND m.user_id=caller AND m.status='active') THEN
  RAISE EXCEPTION 'bot membership required' USING ERRCODE='42501';
 END IF;
 PERFORM 1 FROM bots WHERE id=target_bot FOR UPDATE;
 SELECT u.display_name INTO other
 FROM bot_skills bs
 JOIN account_skills s ON s.id=bs.skill_id
 JOIN users u ON u.id=s.owner_user_id
 WHERE bs.bot_id=target_bot AND bs.enabled AND s.id<>skill AND s.name=skill_name
   AND EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=target_bot AND m.user_id=s.owner_user_id AND m.status='active' AND m.role<>'viewer')
 ORDER BY bs.updated_at,bs.id
 LIMIT 1;
 RETURN other;
END $$;

-- Runtime read of every active skill for the tenant project's bot. The runtime's project-only
-- tenant transaction has no user, so this is the only cross-owner read path; it refuses any
-- project other than the transaction's app.project_id.
CREATE FUNCTION starkbot_run_skills(project uuid)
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
 JOIN users u ON u.id=s.owner_user_id
 WHERE p.id=project
   AND EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=p.bot_id AND m.user_id=s.owner_user_id AND m.status='active' AND m.role<>'viewer')
 ORDER BY bs.updated_at,bs.id;
END $$;

-- Copy the restricted runtime role privileges already granted on projects.
DO $$
DECLARE existing record; target text;
BEGIN
 FOR existing IN SELECT DISTINCT grantee,privilege_type
   FROM information_schema.role_table_grants
   WHERE table_schema='public' AND table_name='projects'
     AND privilege_type IN ('SELECT','INSERT','UPDATE','DELETE') AND grantee<>'PUBLIC'
 LOOP
   FOREACH target IN ARRAY ARRAY['account_skills','bot_skills']
   LOOP
     EXECUTE format('GRANT %s ON TABLE public.%I TO %I',existing.privilege_type,target,existing.grantee);
   END LOOP;
 END LOOP;
END $$;
