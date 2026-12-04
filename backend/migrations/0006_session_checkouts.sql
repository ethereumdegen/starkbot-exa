-- Repository checkouts cloned on demand into a session's workspace. Buildr's
-- /workspaces/{id}/repos is the physical source of truth; a row here is the
-- authority record, written only by a successful journaled repo_clone inside the
-- cloning run's fenced transaction. Tools refuse repositories without a row.
CREATE TABLE session_checkouts (
 project_id uuid NOT NULL REFERENCES projects(id),
 session_id uuid NOT NULL REFERENCES sessions(id),
 workspace_id uuid NOT NULL,
 repo text NOT NULL CHECK (repo ~ '^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$'),
 dir text NOT NULL CHECK (dir ~ '^[A-Za-z0-9_.-]{1,100}$' AND dir NOT IN ('.','..','app')),
 branch text CHECK (branch IS NULL OR branch = 'starkbot/' || session_id::text),
 run_id uuid NOT NULL,
 call_id text NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (session_id, dir),
 UNIQUE (session_id, workspace_id, repo),
 FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id)
);
ALTER TABLE session_checkouts ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON session_checkouts
 USING(project_id=nullif(current_setting('app.project_id',true),'')::uuid)
 WITH CHECK(project_id=nullif(current_setting('app.project_id',true),'')::uuid);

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
   EXECUTE format('GRANT %s ON TABLE public.session_checkouts TO %I',
                  existing.privilege_type,existing.grantee);
 END LOOP;
END $$;
