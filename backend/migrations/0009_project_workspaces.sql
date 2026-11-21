-- Metadata workspaces do not require compute or inference credentials.
ALTER TABLE projects ALTER COLUMN integration_id DROP NOT NULL;
ALTER TABLE projects ALTER COLUMN source_kind SET DEFAULT 'empty';
ALTER TABLE sessions ALTER COLUMN provider DROP NOT NULL, ALTER COLUMN model DROP NOT NULL;
ALTER TABLE sessions ADD CONSTRAINT sessions_inference_pair CHECK ((provider IS NULL) = (model IS NULL));

-- Ordinary channels retain their identity and history even when a project has the same name.
ALTER TABLE channels DROP CONSTRAINT channels_org_id_name_key;
ALTER TABLE channels DROP CONSTRAINT channels_name_check;
ALTER TABLE channels ADD CONSTRAINT channels_name_check CHECK (length(btrim(name)) BETWEEN 1 AND 200);
ALTER TABLE channels ADD COLUMN project_id uuid,
 ADD FOREIGN KEY(org_id,project_id) REFERENCES projects(org_id,id);
CREATE UNIQUE INDEX channels_ordinary_name ON channels(org_id,name) WHERE project_id IS NULL;
CREATE UNIQUE INDEX channels_project ON channels(project_id) WHERE project_id IS NOT NULL;
CREATE FUNCTION starkbot_project_channel() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN
 IF TG_OP='INSERT' THEN
  INSERT INTO channels(id,org_id,project_id,name,created_by) VALUES(gen_random_uuid(),NEW.org_id,NEW.id,NEW.name,NEW.created_by);
 ELSE
  UPDATE channels SET name=NEW.name WHERE org_id=NEW.org_id AND project_id=NEW.id;
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER projects_channel AFTER INSERT OR UPDATE OF name ON projects FOR EACH ROW EXECUTE FUNCTION starkbot_project_channel();
INSERT INTO channels(id,org_id,project_id,name,created_by)
 SELECT gen_random_uuid(),org_id,id,name,created_by FROM projects;

-- No historical board is guessed to belong to an arbitrary existing project.
ALTER TABLE boards ADD COLUMN project_id uuid;
DO $$ DECLARE tenant uuid; imported uuid; BEGIN
 FOR tenant IN SELECT DISTINCT org_id FROM boards LOOP
  imported := gen_random_uuid();
  INSERT INTO projects(id,org_id,name,source_kind) VALUES(imported,tenant,'Imported legacy boards','empty');
  UPDATE boards SET project_id=imported WHERE org_id=tenant;
 END LOOP;
END $$;
ALTER TABLE boards ALTER COLUMN project_id SET NOT NULL,
 ADD FOREIGN KEY(org_id,project_id) REFERENCES projects(org_id,id);
CREATE INDEX boards_project_directory ON boards(org_id,project_id,created_at,id);
CREATE INDEX sessions_project_page ON sessions(org_id,project_id,created_at,id);

-- Keep the original session/project/workspace associations, including unbound legacy sessions.
-- Provider-only conversations participate in the queue; explicit revoked Buildr remains closed.
CREATE OR REPLACE FUNCTION starkbot_next_input() RETURNS TABLE(id uuid,org_id uuid,session_id uuid)
 LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.org_id,p.session_id FROM pending_inputs p JOIN sessions s ON s.org_id=p.org_id AND s.id=p.session_id LEFT JOIN agent_queue_fairness f ON f.org_id=p.org_id
 WHERE p.status='pending' AND NOT s.archived AND s.model IS NOT NULL
 AND EXISTS(SELECT 1 FROM projects j JOIN org_integrations k ON k.org_id=j.org_id AND k.kind=s.provider AND k.revoked_at IS NULL WHERE j.org_id=p.org_id AND j.id=s.project_id AND (j.integration_id IS NULL OR EXISTS(SELECT 1 FROM org_integrations b WHERE b.org_id=j.org_id AND b.id=j.integration_id AND b.kind='buildr' AND b.revoked_at IS NULL)))
 AND (NOT EXISTS(SELECT 1 FROM org_settings o WHERE o.org_id=p.org_id AND o.budget->>'monthly_token_limit' IS NOT NULL)
      OR COALESCE((SELECT sum(COALESCE((r.usage->>'input_tokens')::numeric,0)+COALESCE((r.usage->>'output_tokens')::numeric,0)) FROM runs r WHERE r.org_id=p.org_id AND r.created_at>=(date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')),0)
         < (SELECT (o.budget->>'monthly_token_limit')::numeric FROM org_settings o WHERE o.org_id=p.org_id))
 AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.org_id=p.org_id AND r.session_id=p.session_id AND r.status IN ('queued','running','awaiting_input'))
 AND NOT starkbot_session_unresolved(p.session_id,NULL,NULL)
 ORDER BY f.served_at NULLS FIRST,p.created_at,p.id LIMIT 1
$$;
