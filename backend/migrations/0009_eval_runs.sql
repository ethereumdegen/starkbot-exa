-- Eval-suite runs uploaded by `starkbot-evals suite` with a project API key, so a
-- bot's members can read verdicts, Jev answers and transcript links in the web UI.
-- `results` is the harness's results.json document (partial while running).
CREATE TABLE eval_runs (
 id uuid PRIMARY KEY,
 project_id uuid NOT NULL REFERENCES projects(id),
 suite text NOT NULL CHECK (length(suite) BETWEEN 1 AND 200),
 status text NOT NULL CHECK (status IN ('running','passed','failed','error')),
 results jsonb NOT NULL CHECK (jsonb_typeof(results)='object' AND octet_length(results::text) <= 4194304),
 created_by uuid REFERENCES users(id),
 -- The credential that created the run; only it (or a project admin) may update it.
 credential_id uuid,
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX eval_runs_project_created ON eval_runs(project_id, created_at DESC);

ALTER TABLE eval_runs ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON eval_runs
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
   EXECUTE format('GRANT %s ON TABLE public.eval_runs TO %I',existing.privilege_type,existing.grantee);
 END LOOP;
END $$;
