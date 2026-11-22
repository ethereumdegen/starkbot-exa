-- Dedicated, durable empty-to-repository transition. Existing sessions and provider
-- context are intentionally untouched; project defaults are not publication state.
CREATE TABLE session_publications (
 project_id uuid NOT NULL,
 session_id uuid PRIMARY KEY,
 workspace_id uuid NOT NULL UNIQUE,
 operation_id uuid NOT NULL UNIQUE,
 integration_id uuid NOT NULL,
 integration_version bigint NOT NULL,
 state jsonb NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,integration_id) REFERENCES project_integrations(project_id,id),
 CHECK(state->>'phase'='publication'),
 CHECK(state->>'stage' IN ('preparing','prepared','observing','succeeded'))
);
ALTER TABLE session_publications ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON session_publications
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
   EXECUTE format('GRANT %s ON TABLE public.session_publications TO %I',
                  existing.privilege_type,existing.grantee);
 END LOOP;
END $$;
