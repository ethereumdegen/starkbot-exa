-- Legacy owner labels remain separate, unclaimed tenants; no human identity is invented.
CREATE TABLE legacy_owner_organizations (
 owner text PRIMARY KEY,
 org_id uuid NOT NULL UNIQUE REFERENCES organizations(id)
);
INSERT INTO legacy_owner_organizations(owner,org_id) VALUES ('owner','00000000-0000-0000-0000-000000000001');
DO $$ DECLARE label text; tenant uuid; BEGIN
 FOR label IN SELECT DISTINCT owner FROM sessions UNION SELECT DISTINCT owner FROM runs UNION SELECT DISTINCT owner FROM audit_log LOOP
  IF NOT EXISTS(SELECT 1 FROM legacy_owner_organizations WHERE owner=label) THEN
   tenant := gen_random_uuid();
   INSERT INTO organizations(id,name,created_by,legacy) VALUES(tenant,'Unclaimed legacy: '||left(label,82),NULL,true);
   INSERT INTO legacy_owner_organizations(owner,org_id) VALUES(label,tenant);
  END IF;
 END LOOP;
END $$;
CREATE TABLE org_integrations (
 id uuid PRIMARY KEY, org_id uuid NOT NULL REFERENCES organizations(id),
 kind text NOT NULL CHECK(kind IN ('buildr','openai','anthropic')), name text NOT NULL,
 secret_ciphertext text NOT NULL, metadata jsonb NOT NULL DEFAULT '{}',
 version bigint NOT NULL DEFAULT 1, revoked_at timestamptz,
 created_by uuid REFERENCES users(id), created_at timestamptz NOT NULL DEFAULT now(), UNIQUE(org_id,id)
);
CREATE UNIQUE INDEX org_integrations_live_kind ON org_integrations(org_id,kind) WHERE revoked_at IS NULL;
CREATE TABLE projects (
 id uuid PRIMARY KEY, org_id uuid NOT NULL REFERENCES organizations(id), name text NOT NULL,
 repo text, source_kind text NOT NULL CHECK(source_kind IN ('repo','empty')),
 integration_id uuid NOT NULL, created_by uuid REFERENCES users(id), created_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE(org_id,id), FOREIGN KEY(org_id,integration_id) REFERENCES org_integrations(org_id,id),
 CHECK((source_kind='empty' AND repo IS NULL) OR (source_kind='repo' AND length(repo)>0))
);
CREATE TABLE org_settings (
 org_id uuid PRIMARY KEY REFERENCES organizations(id),
 budget jsonb NOT NULL DEFAULT '{"monthly_token_limit":null}',
 policy jsonb NOT NULL DEFAULT '{"allow_provision":false,"allow_write":false,"allow_shell":false,"allow_publish":false,"allow_public_preview":false}',
 updated_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE sessions ADD COLUMN org_id uuid REFERENCES organizations(id), ADD COLUMN user_id uuid REFERENCES users(id),
 ADD COLUMN title text NOT NULL DEFAULT 'Untitled session', ADD COLUMN project_id uuid, ADD COLUMN task_id uuid,
 ADD COLUMN archived boolean NOT NULL DEFAULT false, ADD COLUMN run_status text,
 ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now();
UPDATE sessions s SET org_id=l.org_id,title=left(s.repo,160) FROM legacy_owner_organizations l WHERE l.owner=s.owner;
ALTER TABLE sessions ALTER COLUMN org_id SET NOT NULL, ADD UNIQUE(org_id,id), ADD FOREIGN KEY(org_id,project_id) REFERENCES projects(org_id,id), ADD FOREIGN KEY(org_id,task_id) REFERENCES notes(org_id,id);
CREATE UNIQUE INDEX sessions_dedicated_branch ON sessions(org_id,project_id,branch) WHERE branch IS NOT NULL AND project_id IS NOT NULL;
ALTER TABLE runs ADD COLUMN org_id uuid REFERENCES organizations(id), ADD COLUMN user_id uuid REFERENCES users(id),
 ADD COLUMN membership_id uuid, ADD COLUMN membership_version bigint, ADD COLUMN credential_id uuid, ADD COLUMN credential_kind text,
 ADD COLUMN integration_id uuid, ADD COLUMN integration_version bigint, ADD COLUMN provider_integration_id uuid, ADD COLUMN provider_integration_version bigint,
 ADD COLUMN command_id uuid, ADD COLUMN input_digest text, ADD COLUMN cancelled_by uuid REFERENCES users(id);
UPDATE runs r SET org_id=l.org_id FROM legacy_owner_organizations l WHERE l.owner=r.owner;
ALTER TABLE runs ALTER COLUMN org_id SET NOT NULL, ADD UNIQUE(org_id,id), ADD UNIQUE(org_id,session_id,id),
 ADD FOREIGN KEY(org_id,session_id) REFERENCES sessions(org_id,id), ADD FOREIGN KEY(org_id,membership_id) REFERENCES memberships(org_id,id),
 ADD FOREIGN KEY(org_id,integration_id) REFERENCES org_integrations(org_id,id), ADD FOREIGN KEY(org_id,provider_integration_id) REFERENCES org_integrations(org_id,id);
CREATE UNIQUE INDEX runs_command_id ON runs(org_id,user_id,command_id) WHERE command_id IS NOT NULL;
ALTER TABLE messages ADD COLUMN org_id uuid, ADD COLUMN user_id uuid REFERENCES users(id);
UPDATE messages m SET org_id=r.org_id FROM runs r WHERE r.id=m.run_id;
ALTER TABLE messages ALTER COLUMN org_id SET NOT NULL, ADD FOREIGN KEY(org_id,session_id,run_id) REFERENCES runs(org_id,session_id,id);
ALTER TABLE events ADD COLUMN org_id uuid;
UPDATE events e SET org_id=r.org_id FROM runs r WHERE r.id=e.run_id;
ALTER TABLE events ALTER COLUMN org_id SET NOT NULL, ADD FOREIGN KEY(org_id,run_id) REFERENCES runs(org_id,id);
ALTER TABLE steering ADD COLUMN org_id uuid, ADD COLUMN user_id uuid REFERENCES users(id), ADD COLUMN membership_id uuid,
 ADD COLUMN membership_version bigint, ADD COLUMN credential_id uuid, ADD COLUMN credential_kind text, ADD COLUMN command_id uuid, ADD COLUMN accepted boolean NOT NULL DEFAULT false;
UPDATE steering e SET org_id=r.org_id FROM runs r WHERE r.id=e.run_id;
ALTER TABLE steering ALTER COLUMN org_id SET NOT NULL, ADD FOREIGN KEY(org_id,run_id) REFERENCES runs(org_id,id), ADD FOREIGN KEY(org_id,membership_id) REFERENCES memberships(org_id,id);
CREATE UNIQUE INDEX steering_commands ON steering(org_id,user_id,command_id) WHERE command_id IS NOT NULL;
ALTER TABLE tool_invocations ADD COLUMN org_id uuid;
UPDATE tool_invocations e SET org_id=r.org_id FROM runs r WHERE r.id=e.run_id;
ALTER TABLE tool_invocations ALTER COLUMN org_id SET NOT NULL, ADD UNIQUE(org_id,run_id,call_id), ADD FOREIGN KEY(org_id,run_id) REFERENCES runs(org_id,id);
ALTER TABLE approvals ADD COLUMN org_id uuid, ADD COLUMN resolved_by uuid REFERENCES users(id), ADD COLUMN approver_membership_id uuid,
 ADD COLUMN approver_membership_version bigint, ADD COLUMN approver_credential_id uuid, ADD COLUMN approver_credential_kind text;
UPDATE approvals e SET org_id=r.org_id FROM runs r WHERE r.id=e.run_id;
ALTER TABLE approvals ALTER COLUMN org_id SET NOT NULL, ADD FOREIGN KEY(org_id,run_id,call_id) REFERENCES tool_invocations(org_id,run_id,call_id), ADD FOREIGN KEY(org_id,approver_membership_id) REFERENCES memberships(org_id,id);
ALTER TABLE audit_log ADD COLUMN org_id uuid, ADD COLUMN user_id uuid REFERENCES users(id);
UPDATE audit_log a SET org_id=l.org_id FROM legacy_owner_organizations l WHERE l.owner=a.owner;
ALTER TABLE audit_log ALTER COLUMN org_id SET NOT NULL;
-- Connection-local tenant context fills journal writes while composite FKs prevent crossed bindings.
ALTER TABLE messages ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
ALTER TABLE events ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
ALTER TABLE steering ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
ALTER TABLE tool_invocations ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
ALTER TABLE approvals ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
ALTER TABLE audit_log ALTER COLUMN org_id SET DEFAULT nullif(current_setting('starkbot.org_id',true),'')::uuid;
CREATE TABLE pending_inputs (
 id uuid PRIMARY KEY, org_id uuid NOT NULL, session_id uuid NOT NULL, user_id uuid NOT NULL REFERENCES users(id),
 membership_id uuid NOT NULL, membership_version bigint NOT NULL, credential_id uuid NOT NULL, credential_kind text NOT NULL,
 command_id uuid, message text NOT NULL CHECK(octet_length(message) BETWEEN 1 AND 32768), created_at timestamptz NOT NULL DEFAULT now(),
 status text NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','consumed','withdrawn','rejected')), run_id uuid,
 FOREIGN KEY(org_id,session_id) REFERENCES sessions(org_id,id), FOREIGN KEY(org_id,membership_id) REFERENCES memberships(org_id,id), FOREIGN KEY(org_id,session_id,run_id) REFERENCES runs(org_id,session_id,id)
);
CREATE UNIQUE INDEX pending_input_commands ON pending_inputs(org_id,user_id,command_id) WHERE command_id IS NOT NULL;
CREATE INDEX pending_input_queue ON pending_inputs(created_at,id) WHERE status='pending';
CREATE TABLE note_session_links (
 org_id uuid NOT NULL,note_id uuid NOT NULL,session_id uuid NOT NULL,created_by uuid REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(org_id,note_id,session_id), FOREIGN KEY(org_id,note_id) REFERENCES notes(org_id,id), FOREIGN KEY(org_id,session_id) REFERENCES sessions(org_id,id)
);
CREATE TABLE session_reads (
 org_id uuid NOT NULL, user_id uuid NOT NULL REFERENCES users(id), session_id uuid NOT NULL,
 position bigint NOT NULL DEFAULT 0 CHECK(position>=0), updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(org_id,user_id,session_id), FOREIGN KEY(org_id,session_id) REFERENCES sessions(org_id,id)
);
DROP INDEX sessions_owner_page;
DROP INDEX audit_owner_page;
ALTER TABLE sessions DROP COLUMN owner;
ALTER TABLE runs DROP COLUMN owner;
ALTER TABLE audit_log DROP COLUMN owner;
CREATE INDEX sessions_org_page ON sessions(org_id,created_at,id);
CREATE INDEX runs_org_queue ON runs(org_id,created_at,id) WHERE status IN ('queued','running');
CREATE INDEX audit_org_page ON audit_log(org_id,id);
UPDATE sessions s SET run_status=(SELECT r.status FROM runs r WHERE r.session_id=s.id ORDER BY r.created_at DESC,r.id DESC LIMIT 1);
CREATE FUNCTION starkbot_session_timestamp() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN NEW.updated_at=clock_timestamp(); RETURN NEW; END $$;
CREATE TRIGGER sessions_timestamp BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION starkbot_session_timestamp();
CREATE FUNCTION starkbot_session_run_status() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN
 UPDATE sessions SET run_status=NEW.status WHERE org_id=NEW.org_id AND id=NEW.session_id;
 RETURN NEW;
END $$;
CREATE TRIGGER runs_session_status AFTER INSERT OR UPDATE OF status ON runs FOR EACH ROW EXECUTE FUNCTION starkbot_session_run_status();
CREATE TABLE agent_queue_fairness (
 org_id uuid PRIMARY KEY REFERENCES organizations(id),
 served_at timestamptz NOT NULL DEFAULT '-infinity'
);
-- Shared read-only uncertainty predicate, retaining ordinary caller RLS.
CREATE FUNCTION starkbot_session_unresolved(target uuid,excluded_run uuid,excluded_call text) RETURNS boolean
 LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT EXISTS(
  SELECT 1 FROM tool_invocations i JOIN runs r ON r.org_id=i.org_id AND r.id=i.run_id
  WHERE r.session_id=target AND (excluded_run IS NULL OR i.run_id<>excluded_run OR i.call_id<>excluded_call)
  AND (COALESCE(i.result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency')
   OR COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency')
   OR (i.result->>'remote_job_id' IS NOT NULL AND COALESCE(i.result->>'disposition','') NOT IN ('remote_finished','remote_not_started'))
   OR (i.checkpoint#>>'{result,remote_job_id}' IS NOT NULL AND COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('remote_finished','remote_not_started'))
   OR ((i.state='indeterminate' OR (i.state='started' AND i.permission<>'read'))
    AND NOT (COALESCE(i.checkpoint->>'phase','')='completed' AND COALESCE(jsonb_typeof(i.checkpoint->'result'),'')='object'
     AND COALESCE(i.checkpoint#>>'{result,disposition}','') IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency'))))
 )
$$;
-- Discovery returns only one queue binding, never tenant data or unrestricted SQL.
CREATE FUNCTION starkbot_next_run() RETURNS TABLE(id uuid,org_id uuid,session_id uuid)
 LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT r.id,r.org_id,r.session_id FROM runs r LEFT JOIN agent_queue_fairness f ON f.org_id=r.org_id
 WHERE r.status IN ('queued','running')
 ORDER BY f.served_at NULLS FIRST,r.created_at,r.id LIMIT 1
$$;
CREATE FUNCTION starkbot_next_input() RETURNS TABLE(id uuid,org_id uuid,session_id uuid)
 LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.org_id,p.session_id FROM pending_inputs p JOIN sessions s ON s.org_id=p.org_id AND s.id=p.session_id LEFT JOIN agent_queue_fairness f ON f.org_id=p.org_id
 WHERE p.status='pending' AND NOT s.archived
 AND EXISTS(SELECT 1 FROM projects j JOIN org_integrations b ON b.org_id=j.org_id AND b.id=j.integration_id AND b.revoked_at IS NULL JOIN org_integrations k ON k.org_id=j.org_id AND k.kind=s.provider AND k.revoked_at IS NULL WHERE j.org_id=p.org_id AND j.id=s.project_id)
 AND (NOT EXISTS(SELECT 1 FROM org_settings o WHERE o.org_id=p.org_id AND o.budget->>'monthly_token_limit' IS NOT NULL)
      OR COALESCE((SELECT sum(COALESCE((r.usage->>'input_tokens')::numeric,0)+COALESCE((r.usage->>'output_tokens')::numeric,0)) FROM runs r WHERE r.org_id=p.org_id AND r.created_at>=(date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')),0)
         < (SELECT (o.budget->>'monthly_token_limit')::numeric FROM org_settings o WHERE o.org_id=p.org_id))
 AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.org_id=p.org_id AND r.session_id=p.session_id AND r.status IN ('queued','running','awaiting_input'))
 AND NOT starkbot_session_unresolved(p.session_id,NULL,NULL)
 ORDER BY f.served_at NULLS FIRST,p.created_at,p.id LIMIT 1
$$;
