-- Phase 3 of REPO_MODEL_PLAN.md: one path. Every project is a bot's agent context,
-- every Agent Chat session works in its bot's shared workspace through checkouts, and
-- no repository is pinned to a project or session. The workspace's own `app`
-- directory becomes an ordinary checkout without a remote until it is published.
--
-- Nothing here silently drops data: any child project, project or session repository,
-- dedicated per-session workspace or legacy publication journal aborts the migration.
DO $$
DECLARE found bigint;
BEGIN
 SELECT count(*) INTO found FROM projects WHERE bot_id IS NULL OR NOT is_agent_context;
 IF found>0 THEN
  RAISE EXCEPTION 'migration 0008 refused: % project(s) are not a bot''s agent context (child projects); move their data and delete them explicitly first',found;
 END IF;
 SELECT count(*) INTO found FROM projects WHERE repo IS NOT NULL OR source_kind<>'empty';
 IF found>0 THEN
  RAISE EXCEPTION 'migration 0008 refused: % project(s) are bound to a repository; repository projects no longer exist',found;
 END IF;
 SELECT count(*) INTO found FROM sessions WHERE repo<>'' OR branch IS NOT NULL;
 IF found>0 THEN
  RAISE EXCEPTION 'migration 0008 refused: % session(s) are bound to a repository or branch; sessions no longer pin repositories',found;
 END IF;
 SELECT count(*) INTO found FROM sessions WHERE workspace_id IS NOT NULL AND NOT bot_workspace;
 IF found>0 THEN
  RAISE EXCEPTION 'migration 0008 refused: % session(s) hold a dedicated workspace; release those workspaces (POST .../release-workspace) first',found;
 END IF;
 SELECT count(*) INTO found FROM session_publications;
 IF found>0 THEN
  RAISE EXCEPTION 'migration 0008 refused: % publication journal(s) of dedicated workspaces exist; reconcile them first',found;
 END IF;
END $$;

-- Projects are bots' agent contexts only: no child projects, no repository source.
DROP FUNCTION starkbot_bot_projects(uuid,text,uuid);
DROP FUNCTION starkbot_bots(uuid,text);
DROP FUNCTION starkbot_projects(uuid,text);
DROP TRIGGER sessions_workspace_guard ON sessions;
DROP FUNCTION starkbot_session_workspace_guard();
ALTER TABLE projects DROP COLUMN repo, DROP COLUMN source_kind, DROP COLUMN is_agent_context;
DROP INDEX projects_bot;
ALTER TABLE projects ALTER COLUMN bot_id SET NOT NULL, ADD CONSTRAINT projects_one_per_bot UNIQUE(bot_id);

-- This bounded-authority discovery helper is the only global project directory.
CREATE FUNCTION starkbot_projects(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,role text,membership_id uuid,membership_version bigint,created_at timestamptz,channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.name,m.role,m.id,m.version,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN project_memberships m ON m.user_id=a.user_id AND m.status='active'
 JOIN projects p ON p.id=m.project_id JOIN channels c ON c.project_id=p.id AND c.is_default
 WHERE kind='session' OR a.project_id=p.id ORDER BY p.created_at,p.id
$$;
CREATE FUNCTION starkbot_bots(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,color text,role text,agent_project_id uuid,agent_project_name text,agent_created_at timestamptz,agent_channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT b.id,b.name,b.color,bm.role,p.id,p.name,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.user_id=a.user_id AND bm.status='active'
 JOIN bots b ON b.id=bm.bot_id
 JOIN projects p ON p.bot_id=b.id
 JOIN channels c ON c.project_id=p.id AND c.is_default
 WHERE kind='session' OR a.project_id=p.id
 ORDER BY b.created_at,b.id
$$;
CREATE OR REPLACE FUNCTION starkbot_bot_authority(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(bot_id uuid,role text,agent_project_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT b.id,bm.role,p.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active'
 JOIN bots b ON b.id=bm.bot_id
 JOIN projects p ON p.bot_id=b.id
 WHERE kind='session' OR a.project_id=p.id
$$;
CREATE OR REPLACE FUNCTION starkbot_bot_skills(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(section text,role text,skill_id uuid,name text,description text,body text,hidden boolean,owner_id uuid,owner_name text,enabled boolean)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 WITH caller AS (
  SELECT a.user_id,bm.role
  FROM starkbot_identity_refresh(credential,kind) a
  JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active'
  JOIN projects p ON p.bot_id=target_bot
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
CREATE OR REPLACE FUNCTION starkbot_bot_disable_skill(credential uuid,kind text,target_bot uuid,skill uuid)
RETURNS boolean
LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 SELECT a.user_id INTO actor
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active' AND bm.role='admin'
 JOIN projects p ON p.bot_id=target_bot
 WHERE kind='session' OR a.project_id=p.id;
 IF actor IS NULL THEN
  RAISE EXCEPTION 'bot admin authority required' USING ERRCODE='42501';
 END IF;
 UPDATE bot_skills SET enabled=false,updated_by=actor,updated_at=now() WHERE bot_id=target_bot AND skill_id=skill AND enabled;
 RETURN FOUND;
END $$;

-- Sessions pin no repository or branch and never hold a dedicated workspace: a bound
-- session is attached to its bot's shared workspace.
DROP INDEX sessions_dedicated_workspace;
DROP INDEX sessions_shared_workspace;
ALTER TABLE sessions DROP CONSTRAINT sessions_bot_workspace_bound;
ALTER TABLE sessions DROP COLUMN bot_workspace, DROP COLUMN repo, DROP COLUMN branch;
CREATE INDEX sessions_workspace ON sessions(workspace_id) WHERE workspace_id IS NOT NULL;
-- A session binds only to its own bot's current workspace (any tenant, hence definer).
CREATE FUNCTION starkbot_session_workspace_guard() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
BEGIN
 IF NEW.workspace_id IS NOT NULL AND (TG_OP='INSERT' OR NEW.workspace_id IS DISTINCT FROM OLD.workspace_id)
    AND NOT EXISTS(SELECT 1 FROM bot_workspaces b WHERE b.project_id=NEW.project_id AND b.workspace_id=NEW.workspace_id) THEN
  RAISE EXCEPTION 'a session workspace must be its bot''s workspace' USING ERRCODE='23514';
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER sessions_workspace_guard BEFORE INSERT OR UPDATE OF workspace_id ON sessions
 FOR EACH ROW EXECUTE FUNCTION starkbot_session_workspace_guard();
-- Tombstones: a workspace ever recorded as a bot workspace (replaced or retired) is
-- never recorded again, for this bot or any other.
CREATE FUNCTION starkbot_bot_workspace_guard() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
BEGIN
 IF (TG_OP='INSERT' OR NEW.workspace_id<>OLD.workspace_id)
    AND EXISTS(SELECT 1 FROM bot_workspace_history h WHERE h.workspace_id=NEW.workspace_id) THEN
  RAISE EXCEPTION 'a workspace that was ever a bot workspace is never recorded again' USING ERRCODE='23505';
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER bot_workspaces_guard BEFORE INSERT OR UPDATE OF workspace_id ON bot_workspaces
 FOR EACH ROW EXECUTE FUNCTION starkbot_bot_workspace_guard();

-- The workspace's `app` directory is an ordinary checkout: `repo` is NULL until
-- publish_repository publishes it, then names its new remote. Rows recorded by this
-- migration (existing bot workspaces) carry no cloning run.
ALTER TABLE workspace_checkouts DROP CONSTRAINT workspace_checkouts_dir_check;
ALTER TABLE workspace_checkouts
 ALTER COLUMN repo DROP NOT NULL,
 ALTER COLUMN run_id DROP NOT NULL,
 ALTER COLUMN call_id DROP NOT NULL,
 ADD CONSTRAINT workspace_checkouts_dir_check CHECK (dir ~ '^[A-Za-z0-9_.-]{1,100}$' AND dir NOT IN ('.','..')),
 ADD CONSTRAINT workspace_checkouts_unpublished_app CHECK (repo IS NOT NULL OR dir='app'),
 ADD CONSTRAINT workspace_checkouts_recorded_by CHECK ((run_id IS NULL)=(call_id IS NULL));
INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session)
SELECT project_id,workspace_id,NULL,'app',created_by_session FROM bot_workspaces
ON CONFLICT DO NOTHING;

-- Publication journals publish a workspace's `app` checkout (once per workspace); the
-- publishing session holds its lease and owns the published branch.
ALTER TABLE session_publications DROP CONSTRAINT session_publications_pkey;
ALTER TABLE session_publications DROP CONSTRAINT session_publications_workspace_id_key;
ALTER TABLE session_publications ADD PRIMARY KEY (workspace_id);
CREATE INDEX session_publications_session ON session_publications(session_id);
