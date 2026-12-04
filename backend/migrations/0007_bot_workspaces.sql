-- Phase 2 of REPO_MODEL_PLAN.md: one persistent Buildr workspace per bot, shared by
-- its Agent Chat sessions (agent-context projects without a repository). Legacy
-- repository projects and child projects keep dedicated per-session workspaces.
CREATE TABLE bot_workspaces (
 project_id uuid PRIMARY KEY REFERENCES projects(id),
 workspace_id uuid NOT NULL UNIQUE,
 -- The Buildr connection that created (and owns) the workspace. Runs pinned to any
 -- other connection, or to a revoked one, never reuse it.
 integration_id uuid NOT NULL,
 integration_version bigint NOT NULL CHECK(integration_version>0),
 created_by_session uuid NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(project_id,created_by_session) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,integration_id) REFERENCES project_integrations(project_id,id)
);
-- Tombstones: every workspace ever recorded as a bot workspace, kept after it is
-- replaced or retired, so it can never become a dedicated session workspace.
CREATE TABLE bot_workspace_history (
 workspace_id uuid PRIMARY KEY,
 project_id uuid NOT NULL REFERENCES projects(id),
 recorded_at timestamptz NOT NULL DEFAULT now()
);
CREATE FUNCTION starkbot_bot_workspace_history() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
BEGIN
 INSERT INTO bot_workspace_history(workspace_id,project_id) VALUES(NEW.workspace_id,NEW.project_id)
 ON CONFLICT(workspace_id) DO NOTHING;
 RETURN NEW;
END $$;
CREATE TRIGGER bot_workspaces_history AFTER INSERT OR UPDATE OF workspace_id ON bot_workspaces
 FOR EACH ROW EXECUTE FUNCTION starkbot_bot_workspace_history();

-- sessions.workspace_id stops being globally unique: sessions attached to their bot's
-- workspace share it, every other binding stays dedicated.
ALTER TABLE sessions ADD COLUMN bot_workspace boolean NOT NULL DEFAULT false;
ALTER TABLE sessions ADD CONSTRAINT sessions_bot_workspace_bound CHECK(NOT bot_workspace OR workspace_id IS NOT NULL);
ALTER TABLE sessions DROP CONSTRAINT sessions_workspace_id_key;
CREATE UNIQUE INDEX sessions_dedicated_workspace ON sessions(workspace_id) WHERE NOT bot_workspace;
CREATE INDEX sessions_shared_workspace ON sessions(workspace_id) WHERE bot_workspace;
-- A shared binding must name this agent context's bot workspace when it is made and
-- never carries a session repository (publication would turn the shared app directory
-- into one session's repository). A workspace that is or ever was a bot workspace, or
-- that any session shares, is never bound as a dedicated workspace (any tenant, hence
-- definer).
CREATE FUNCTION starkbot_session_workspace_guard() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
BEGIN
 IF NEW.bot_workspace THEN
  IF NEW.repo<>'' THEN
   RAISE EXCEPTION 'a session sharing its bot''s workspace has no session repository' USING ERRCODE='23514';
  END IF;
  IF (TG_OP='INSERT' OR NOT OLD.bot_workspace OR NEW.workspace_id IS DISTINCT FROM OLD.workspace_id)
     AND NOT EXISTS(SELECT 1 FROM bot_workspaces b JOIN projects p ON p.id=b.project_id
     WHERE b.project_id=NEW.project_id AND b.workspace_id=NEW.workspace_id
     AND p.is_agent_context AND p.source_kind='empty') THEN
   RAISE EXCEPTION 'a shared session workspace must be its agent context''s bot workspace' USING ERRCODE='23514';
  END IF;
 ELSIF NEW.workspace_id IS NOT NULL AND (
   EXISTS(SELECT 1 FROM bot_workspace_history h WHERE h.workspace_id=NEW.workspace_id)
   OR EXISTS(SELECT 1 FROM sessions o WHERE o.workspace_id=NEW.workspace_id AND o.bot_workspace AND o.id<>NEW.id)) THEN
  RAISE EXCEPTION 'a bot workspace cannot be a dedicated session workspace' USING ERRCODE='23505';
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER sessions_workspace_guard BEFORE INSERT OR UPDATE OF workspace_id,bot_workspace,repo ON sessions
 FOR EACH ROW EXECUTE FUNCTION starkbot_session_workspace_guard();

-- Checkouts belong to the workspace, not to the session that cloned them. Buildr's
-- /workspaces/{id}/repos stays the physical source of truth; a row is the authority
-- record, written only by a successful journaled repo_clone in the cloning run's
-- fenced transaction. The working tree is shared, so mutating tools need its lease.
CREATE TABLE workspace_checkouts (
 project_id uuid NOT NULL REFERENCES projects(id),
 workspace_id uuid NOT NULL,
 repo text NOT NULL CHECK (repo ~ '^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$'),
 dir text NOT NULL CHECK (dir ~ '^[A-Za-z0-9_.-]{1,100}$' AND dir NOT IN ('.','..','app')),
 -- Untrusted repository text (the clone's checked-out branch); NULL when unknown.
 default_branch text CHECK (default_branch IS NULL OR (length(default_branch) BETWEEN 1 AND 255
   AND left(default_branch,1)<>'-' AND default_branch !~ '[[:space:][:cntrl:]]')),
 created_by_session uuid NOT NULL,
 run_id uuid NOT NULL,
 call_id text NOT NULL,
 lease_session_id uuid,
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (workspace_id, dir),
 UNIQUE (workspace_id, repo),
 UNIQUE (project_id, workspace_id, dir),
 FOREIGN KEY(project_id,created_by_session) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,lease_session_id) REFERENCES sessions(project_id,id)
);
-- Per-session branches inside a shared checkout, created by that session's first commit.
CREATE TABLE checkout_branches (
 project_id uuid NOT NULL REFERENCES projects(id),
 session_id uuid NOT NULL,
 workspace_id uuid NOT NULL,
 dir text NOT NULL,
 branch text NOT NULL CHECK (branch = 'starkbot/' || session_id::text),
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (session_id, workspace_id, dir),
 FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,workspace_id,dir) REFERENCES workspace_checkouts(project_id,workspace_id,dir) ON DELETE CASCADE
);

-- Move phase-1 session checkouts forward. Each was cloned into its session's dedicated
-- workspace; that session keeps the lease because its tree may hold uncommitted work.
INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id,lease_session_id,created_at)
SELECT DISTINCT ON (workspace_id,dir) project_id,workspace_id,repo,dir,session_id,run_id,call_id,session_id,created_at
FROM session_checkouts ORDER BY workspace_id,dir,created_at
ON CONFLICT DO NOTHING;
INSERT INTO checkout_branches(project_id,session_id,workspace_id,dir,branch,created_at)
SELECT s.project_id,s.session_id,s.workspace_id,s.dir,s.branch,s.created_at
FROM session_checkouts s JOIN workspace_checkouts w
 ON w.project_id=s.project_id AND w.workspace_id=s.workspace_id AND w.dir=s.dir AND w.repo=s.repo
WHERE s.branch IS NOT NULL
ON CONFLICT DO NOTHING;
DROP TABLE session_checkouts;

ALTER TABLE bot_workspace_history ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON bot_workspace_history
 USING(project_id=nullif(current_setting('app.project_id',true),'')::uuid)
 WITH CHECK(project_id=nullif(current_setting('app.project_id',true),'')::uuid);
ALTER TABLE bot_workspaces ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON bot_workspaces
 USING(project_id=nullif(current_setting('app.project_id',true),'')::uuid)
 WITH CHECK(project_id=nullif(current_setting('app.project_id',true),'')::uuid);
ALTER TABLE workspace_checkouts ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON workspace_checkouts
 USING(project_id=nullif(current_setting('app.project_id',true),'')::uuid)
 WITH CHECK(project_id=nullif(current_setting('app.project_id',true),'')::uuid);
ALTER TABLE checkout_branches ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON checkout_branches
 USING(project_id=nullif(current_setting('app.project_id',true),'')::uuid)
 WITH CHECK(project_id=nullif(current_setting('app.project_id',true),'')::uuid);

-- Explicit per-workspace run guard. The global scheduler lease already admits one root
-- run, which serializes a shared workspace; this keeps it so if concurrency is raised.
CREATE OR REPLACE FUNCTION starkbot_next_run() RETURNS TABLE(id uuid,project_id uuid,session_id uuid)
LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT r.id,r.project_id,r.session_id FROM runs r JOIN sessions s ON s.project_id=r.project_id AND s.id=r.session_id
 LEFT JOIN agent_queue_fairness f ON f.project_id=r.project_id
 WHERE r.status IN ('queued','running')
 AND (s.workspace_id IS NULL OR NOT EXISTS(SELECT 1 FROM sessions o JOIN runs x ON x.project_id=o.project_id AND x.session_id=o.id
  WHERE o.workspace_id=s.workspace_id AND o.id<>s.id AND x.status='running'))
 ORDER BY f.served_at NULLS FIRST,r.created_at,r.id LIMIT 1
$$;

-- Preserve limited runtime roles already granted access to sessions.
DO $$
DECLARE existing record;
BEGIN
 FOR existing IN SELECT DISTINCT grantee,privilege_type
   FROM information_schema.role_table_grants
   WHERE table_schema='public' AND table_name='sessions'
     AND privilege_type IN ('SELECT','INSERT','UPDATE','DELETE')
     AND grantee<>'PUBLIC'
 LOOP
   EXECUTE format('GRANT %s ON TABLE public.bot_workspaces TO %I',existing.privilege_type,existing.grantee);
   EXECUTE format('GRANT %s ON TABLE public.bot_workspace_history TO %I',existing.privilege_type,existing.grantee);
   EXECUTE format('GRANT %s ON TABLE public.workspace_checkouts TO %I',existing.privilege_type,existing.grantee);
   EXECUTE format('GRANT %s ON TABLE public.checkout_branches TO %I',existing.privilege_type,existing.grantee);
 END LOOP;
END $$;
