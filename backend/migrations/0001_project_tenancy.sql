-- Greenfield project-only schema. Runtime uses a non-owner NOBYPASSRLS role;
-- only the migration/operator role owns tables and SECURITY DEFINER functions.
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
CREATE TABLE users (
 id uuid PRIMARY KEY,email text NOT NULL,display_name text NOT NULL,picture text,
 disabled_at timestamptz,created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE external_identities (
 user_id uuid NOT NULL REFERENCES users(id),issuer text NOT NULL,subject text NOT NULL,
 PRIMARY KEY(issuer,subject),UNIQUE(user_id,issuer)
);
CREATE TABLE auth_sessions (
 id uuid PRIMARY KEY,user_id uuid NOT NULL REFERENCES users(id),token_hash text NOT NULL UNIQUE,
 csrf_hash text NOT NULL,expires_at timestamptz NOT NULL,revoked_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX auth_sessions_user ON auth_sessions(user_id);
CREATE TABLE oauth_attempts (
 state_hash text PRIMARY KEY,browser_hash text NOT NULL,verifier text NOT NULL,nonce text NOT NULL,
 return_to text NOT NULL DEFAULT '/',expires_at timestamptz NOT NULL,created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE projects (
 id uuid PRIMARY KEY,name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 200),repo text,
 source_kind text NOT NULL DEFAULT 'empty' CHECK(source_kind IN ('repo','empty')),
 created_by uuid REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),
 CHECK((source_kind='empty' AND repo IS NULL) OR (source_kind='repo' AND length(repo)>0))
);
CREATE TABLE project_memberships (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),user_id uuid NOT NULL REFERENCES users(id),
 role text NOT NULL CHECK(role IN ('admin','member','viewer')),version bigint NOT NULL DEFAULT 1 CHECK(version>0),
 status text NOT NULL DEFAULT 'active' CHECK(status IN ('active','removed')),created_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE(project_id,user_id),UNIQUE(project_id,id),UNIQUE(project_id,id,user_id)
);
CREATE INDEX project_memberships_user ON project_memberships(user_id) WHERE status='active';
CREATE TABLE invitations (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),email text NOT NULL,
 role text NOT NULL CHECK(role IN ('admin','member','viewer')),token_hash text NOT NULL UNIQUE,
 created_by uuid NOT NULL REFERENCES users(id),expires_at timestamptz NOT NULL,
 accepted_at timestamptz,accepted_by uuid REFERENCES users(id),revoked_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(project_id,id)
);
CREATE INDEX invitations_project ON invitations(project_id);
CREATE TABLE api_keys (
 id uuid PRIMARY KEY,name text NOT NULL CHECK(length(name) BETWEEN 1 AND 100),key_hash text NOT NULL UNIQUE,
 scope text NOT NULL CHECK(scope IN ('read','control','admin')),created_at timestamptz NOT NULL DEFAULT now(),revoked_at timestamptz,
 project_id uuid NOT NULL REFERENCES projects(id),user_id uuid NOT NULL REFERENCES users(id),
 membership_id uuid NOT NULL,membership_version bigint NOT NULL CHECK(membership_version>0),expires_at timestamptz,
 FOREIGN KEY(project_id,membership_id,user_id) REFERENCES project_memberships(project_id,id,user_id)
);
CREATE TABLE device_authorizations (
 id uuid PRIMARY KEY,device_hash text NOT NULL UNIQUE,user_code_hash text NOT NULL UNIQUE,
 expires_at timestamptz NOT NULL,last_polled_at timestamptz,
 approved_by uuid REFERENCES users(id),project_id uuid REFERENCES projects(id),membership_version bigint,
 scope text CHECK(scope IN ('read','control','admin')),name text,key_id uuid REFERENCES api_keys(id),consumed_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE project_integrations (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),
 kind text NOT NULL CHECK(kind IN ('buildr','openai','anthropic')),name text NOT NULL,
 secret_ciphertext text NOT NULL,metadata jsonb NOT NULL DEFAULT '{}',version bigint NOT NULL DEFAULT 1 CHECK(version>0),
 revoked_at timestamptz,created_by uuid REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(project_id,id)
);
CREATE UNIQUE INDEX project_integrations_live_kind ON project_integrations(project_id,kind) WHERE revoked_at IS NULL;
CREATE TABLE project_settings (
 project_id uuid PRIMARY KEY REFERENCES projects(id),budget jsonb NOT NULL DEFAULT '{"monthly_token_limit":null}',
 policy jsonb NOT NULL DEFAULT '{"allow_provision":false,"allow_write":false,"allow_shell":false,"allow_publish":false,"allow_public_preview":false}',
 updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE channels (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),
 name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 200),created_by uuid REFERENCES users(id),
 created_at timestamptz NOT NULL DEFAULT now(),is_default boolean NOT NULL DEFAULT false,UNIQUE(project_id,id)
);
CREATE UNIQUE INDEX channels_default ON channels(project_id) WHERE is_default;
CREATE UNIQUE INDEX channels_ordinary_name ON channels(project_id,name) WHERE NOT is_default;
CREATE INDEX channels_directory ON channels(project_id,created_at,id);
CREATE FUNCTION starkbot_project_channel() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN
 IF TG_OP='INSERT' THEN
  INSERT INTO channels(id,project_id,name,created_by,is_default) VALUES(gen_random_uuid(),NEW.id,NEW.name,NEW.created_by,true);
 ELSE
  UPDATE channels SET name=NEW.name WHERE project_id=NEW.id AND is_default;
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER projects_channel AFTER INSERT OR UPDATE OF name ON projects FOR EACH ROW EXECUTE FUNCTION starkbot_project_channel();
CREATE TABLE chat_messages (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,channel_id uuid NOT NULL,author_id uuid NOT NULL REFERENCES users(id),
 body text NOT NULL CHECK(length(body)<=32000),reply_to uuid,version bigint NOT NULL DEFAULT 1 CHECK(version>0),
 position bigint NOT NULL CHECK(position>0),created_at timestamptz NOT NULL DEFAULT now(),edited_at timestamptz,deleted_at timestamptz,
 UNIQUE(project_id,id),UNIQUE(project_id,channel_id,id),UNIQUE(project_id,channel_id,position),
 FOREIGN KEY(project_id,channel_id) REFERENCES channels(project_id,id),
 FOREIGN KEY(project_id,channel_id,reply_to) REFERENCES chat_messages(project_id,channel_id,id)
);
CREATE INDEX chat_messages_page ON chat_messages(project_id,channel_id,position DESC);
CREATE INDEX chat_messages_reply ON chat_messages(project_id,reply_to,position);
CREATE INDEX chat_messages_search ON chat_messages USING gin(to_tsvector('simple',body)) WHERE deleted_at IS NULL;
CREATE TABLE chat_message_revisions (
 project_id uuid NOT NULL,message_id uuid NOT NULL,version bigint NOT NULL,body text NOT NULL,
 actor_id uuid NOT NULL REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,message_id,version),
 FOREIGN KEY(project_id,message_id) REFERENCES chat_messages(project_id,id)
);
CREATE TABLE chat_read_positions (
 project_id uuid NOT NULL,channel_id uuid NOT NULL,user_id uuid NOT NULL,position bigint NOT NULL CHECK(position>=0),
 updated_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,channel_id,user_id),
 FOREIGN KEY(project_id,channel_id) REFERENCES channels(project_id,id),
 FOREIGN KEY(project_id,user_id) REFERENCES project_memberships(project_id,user_id)
);
CREATE TABLE boards (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 100),
 version bigint NOT NULL DEFAULT 1,created_by uuid NOT NULL REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(project_id,id)
);
CREATE INDEX boards_directory ON boards(project_id,created_at,id);
CREATE TABLE board_columns (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,board_id uuid NOT NULL,name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 100),
 rank bigint NOT NULL,version bigint NOT NULL DEFAULT 1,UNIQUE(project_id,id),UNIQUE(project_id,board_id,id),
 FOREIGN KEY(project_id,board_id) REFERENCES boards(project_id,id)
);
CREATE INDEX board_columns_order ON board_columns(project_id,board_id,rank,id);
CREATE TABLE notes (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,board_id uuid NOT NULL,column_id uuid NOT NULL,
 title text NOT NULL CHECK(length(btrim(title)) BETWEEN 1 AND 300),body text NOT NULL DEFAULT '' CHECK(length(body)<=64000),
 color text NOT NULL DEFAULT 'yellow' CHECK(length(color) BETWEEN 1 AND 32),
 x double precision NOT NULL DEFAULT 0 CHECK(x BETWEEN -1000000 AND 1000000),
 y double precision NOT NULL DEFAULT 0 CHECK(y BETWEEN -1000000 AND 1000000),
 width double precision NOT NULL DEFAULT 240 CHECK(width BETWEEN 80 AND 4000),
 height double precision NOT NULL DEFAULT 160 CHECK(height BETWEEN 60 AND 4000),
 rank bigint NOT NULL,version bigint NOT NULL DEFAULT 1 CHECK(version>0),placement_version bigint NOT NULL DEFAULT 1 CHECK(placement_version>0),
 assignee_id uuid,due_date date,labels jsonb NOT NULL DEFAULT '[]' CHECK(jsonb_typeof(labels)='array'),
 checklist jsonb NOT NULL DEFAULT '[]' CHECK(jsonb_typeof(checklist)='array'),archived boolean NOT NULL DEFAULT false,
 created_by uuid NOT NULL REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),updated_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE(project_id,id),UNIQUE(project_id,board_id,id),FOREIGN KEY(project_id,board_id) REFERENCES boards(project_id,id),
 FOREIGN KEY(project_id,board_id,column_id) REFERENCES board_columns(project_id,board_id,id),
 FOREIGN KEY(project_id,assignee_id) REFERENCES project_memberships(project_id,user_id)
);
CREATE INDEX notes_board_order ON notes(project_id,board_id,column_id,rank,id);
CREATE INDEX notes_board_page ON notes(project_id,board_id,created_at DESC,id DESC);
CREATE TABLE note_revisions (
 project_id uuid NOT NULL,note_id uuid NOT NULL,version bigint NOT NULL,placement_version bigint NOT NULL,snapshot jsonb NOT NULL,
 actor_id uuid NOT NULL REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,note_id,version,placement_version),
 FOREIGN KEY(project_id,note_id) REFERENCES notes(project_id,id)
);
CREATE TABLE note_comments (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,note_id uuid NOT NULL,author_id uuid NOT NULL REFERENCES users(id),
 body text NOT NULL CHECK(length(btrim(body)) BETWEEN 1 AND 32000),created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(project_id,id),
 FOREIGN KEY(project_id,note_id) REFERENCES notes(project_id,id)
);
CREATE INDEX note_comments_page ON note_comments(project_id,note_id,created_at,id);
CREATE TABLE chat_note_links (
 project_id uuid NOT NULL,note_id uuid NOT NULL,chat_message_id uuid NOT NULL,created_by uuid NOT NULL REFERENCES users(id),
 created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,note_id,chat_message_id),
 FOREIGN KEY(project_id,note_id) REFERENCES notes(project_id,id),FOREIGN KEY(project_id,chat_message_id) REFERENCES chat_messages(project_id,id)
);
CREATE TABLE sessions (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),user_id uuid REFERENCES users(id),
 title text NOT NULL DEFAULT 'Untitled session',task_id uuid,archived boolean NOT NULL DEFAULT false,run_status text,
 updated_at timestamptz NOT NULL DEFAULT now(),repo text NOT NULL,provider text,model text,workspace_id uuid UNIQUE,
 branch text,policy jsonb NOT NULL,context jsonb,created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(project_id,id),
 CHECK((provider IS NULL)=(model IS NULL)),FOREIGN KEY(project_id,task_id) REFERENCES notes(project_id,id)
);
CREATE INDEX sessions_project_page ON sessions(project_id,created_at,id);
CREATE UNIQUE INDEX sessions_dedicated_branch ON sessions(project_id,branch) WHERE branch IS NOT NULL;
CREATE TABLE runs (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,session_id uuid NOT NULL REFERENCES sessions(id),
 user_id uuid REFERENCES users(id),membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,
 integration_id uuid,integration_version bigint,provider_integration_id uuid,provider_integration_version bigint,
 command_id uuid,input_digest text,cancelled_by uuid REFERENCES users(id),
 status text NOT NULL CHECK(status IN ('queued','running','awaiting_input','succeeded','failed','cancelled')),
 final_text text NOT NULL DEFAULT '',error text,usage jsonb NOT NULL DEFAULT '{"input_tokens":0,"output_tokens":0}',remote_job jsonb,
 cancel_requested boolean NOT NULL DEFAULT false,fence bigint NOT NULL DEFAULT 0,event_bytes bigint NOT NULL DEFAULT 0,
 output_limited boolean NOT NULL DEFAULT false,created_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE(project_id,id),UNIQUE(project_id,session_id,id),FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,membership_id,user_id) REFERENCES project_memberships(project_id,id,user_id),
 FOREIGN KEY(project_id,integration_id) REFERENCES project_integrations(project_id,id),
 FOREIGN KEY(project_id,provider_integration_id) REFERENCES project_integrations(project_id,id),
 CHECK((integration_id IS NULL)=(integration_version IS NULL)),
 CHECK((provider_integration_id IS NULL)=(provider_integration_version IS NULL))
);
CREATE UNIQUE INDEX runs_one_active_session ON runs(session_id) WHERE status IN ('queued','running','awaiting_input');
CREATE UNIQUE INDEX runs_command_id ON runs(project_id,user_id,command_id) WHERE command_id IS NOT NULL;
CREATE INDEX runs_queue ON runs(created_at,id) WHERE status IN ('queued','running');
CREATE INDEX runs_project_queue ON runs(project_id,created_at,id) WHERE status IN ('queued','running');
CREATE INDEX runs_session_page ON runs(session_id,created_at,id);
CREATE TABLE messages (
 id bigserial PRIMARY KEY,project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid,
 session_id uuid NOT NULL REFERENCES sessions(id),run_id uuid NOT NULL REFERENCES runs(id),message jsonb NOT NULL,
 user_id uuid REFERENCES users(id),created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(project_id,session_id,run_id) REFERENCES runs(project_id,session_id,id)
);
CREATE INDEX messages_session_page ON messages(session_id,id);
CREATE UNIQUE INDEX messages_tool_result ON messages(run_id,(message->>'tool_call_id')) WHERE message->>'role'='tool';
CREATE TABLE events (
 id bigserial PRIMARY KEY,project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid,
 run_id uuid NOT NULL REFERENCES runs(id),kind text NOT NULL,data jsonb NOT NULL,created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(project_id,run_id) REFERENCES runs(project_id,id)
);
CREATE INDEX events_run_page ON events(run_id,id);
CREATE TABLE steering (
 id bigserial PRIMARY KEY,project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid,
 run_id uuid NOT NULL REFERENCES runs(id),message text NOT NULL,consumed boolean NOT NULL DEFAULT false,
 user_id uuid REFERENCES users(id),membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,
 command_id uuid,accepted boolean NOT NULL DEFAULT false,created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(project_id,run_id) REFERENCES runs(project_id,id),
 FOREIGN KEY(project_id,membership_id,user_id) REFERENCES project_memberships(project_id,id,user_id)
);
CREATE INDEX steering_pending ON steering(run_id,id) WHERE NOT consumed;
CREATE UNIQUE INDEX steering_commands ON steering(project_id,user_id,command_id) WHERE command_id IS NOT NULL;
CREATE TABLE tool_invocations (
 project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid,
 run_id uuid NOT NULL REFERENCES runs(id),call_id text NOT NULL,call jsonb NOT NULL,digest text NOT NULL,permission text NOT NULL,
 state text NOT NULL CHECK(state IN ('prepared','started','completed','indeterminate')),checkpoint jsonb,result jsonb,fence bigint NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(run_id,call_id),UNIQUE(project_id,run_id,call_id),
 FOREIGN KEY(project_id,run_id) REFERENCES runs(project_id,id)
);
CREATE TABLE approvals (
 id uuid PRIMARY KEY,project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid,
 run_id uuid NOT NULL REFERENCES runs(id),call_id text NOT NULL,tool_call jsonb NOT NULL,digest text NOT NULL,binding jsonb NOT NULL,
 status text NOT NULL CHECK(status IN ('pending','approved','denied','expired','consumed')),expires_at timestamptz NOT NULL,
 resolved_by uuid REFERENCES users(id),approver_membership_id uuid,approver_membership_version bigint,
 approver_credential_id uuid,approver_credential_kind text,created_at timestamptz NOT NULL DEFAULT now(),UNIQUE(run_id,call_id),
 FOREIGN KEY(project_id,run_id,call_id) REFERENCES tool_invocations(project_id,run_id,call_id),
 FOREIGN KEY(project_id,approver_membership_id,resolved_by) REFERENCES project_memberships(project_id,id,user_id)
);
CREATE TABLE scheduler_lease (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),holder uuid,token bigint NOT NULL DEFAULT 0,
 run_id uuid REFERENCES runs(id),expires_at timestamptz NOT NULL DEFAULT '-infinity'
);
INSERT INTO scheduler_lease(singleton) VALUES(true);
CREATE TABLE audit_log (
 id bigserial PRIMARY KEY,project_id uuid NOT NULL DEFAULT nullif(current_setting('app.project_id',true),'')::uuid REFERENCES projects(id),
 user_id uuid REFERENCES users(id),action text NOT NULL,resource_id uuid NOT NULL,data jsonb NOT NULL,created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX audit_project_page ON audit_log(project_id,id);
CREATE TABLE pending_inputs (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,session_id uuid NOT NULL,user_id uuid NOT NULL REFERENCES users(id),
 membership_id uuid NOT NULL,membership_version bigint NOT NULL,credential_id uuid NOT NULL,credential_kind text NOT NULL,
 command_id uuid,message text NOT NULL CHECK(octet_length(message) BETWEEN 1 AND 32768),created_at timestamptz NOT NULL DEFAULT now(),
 status text NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','consumed','withdrawn','rejected')),run_id uuid,
 FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,membership_id,user_id) REFERENCES project_memberships(project_id,id,user_id),
 FOREIGN KEY(project_id,session_id,run_id) REFERENCES runs(project_id,session_id,id)
);
CREATE UNIQUE INDEX pending_input_commands ON pending_inputs(project_id,user_id,command_id) WHERE command_id IS NOT NULL;
CREATE INDEX pending_input_queue ON pending_inputs(created_at,id) WHERE status='pending';
CREATE TABLE note_session_links (
 project_id uuid NOT NULL,note_id uuid NOT NULL,session_id uuid NOT NULL,created_by uuid REFERENCES users(id),
 created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,note_id,session_id),
 FOREIGN KEY(project_id,note_id) REFERENCES notes(project_id,id),FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id)
);
CREATE TABLE session_reads (
 project_id uuid NOT NULL,user_id uuid NOT NULL REFERENCES users(id),session_id uuid NOT NULL,
 position bigint NOT NULL DEFAULT 0 CHECK(position>=0),updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(project_id,user_id,session_id),FOREIGN KEY(project_id,session_id) REFERENCES sessions(project_id,id),
 FOREIGN KEY(project_id,user_id) REFERENCES project_memberships(project_id,user_id)
);
CREATE TABLE agent_queue_fairness (
 project_id uuid PRIMARY KEY REFERENCES projects(id),served_at timestamptz NOT NULL DEFAULT '-infinity'
);
CREATE TABLE command_receipts (
 project_id uuid NOT NULL REFERENCES projects(id),actor_id uuid NOT NULL REFERENCES users(id),command_id uuid NOT NULL,
 request_digest text NOT NULL,result jsonb NOT NULL,created_at timestamptz NOT NULL DEFAULT now(),PRIMARY KEY(project_id,actor_id,command_id)
);
CREATE TABLE collaboration_audit (
 id uuid PRIMARY KEY,project_id uuid NOT NULL REFERENCES projects(id),actor_id uuid NOT NULL REFERENCES users(id),credential_id uuid NOT NULL,
 action text NOT NULL,resource_id uuid NOT NULL,data jsonb NOT NULL,created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX collaboration_audit_project ON collaboration_audit(project_id,created_at,id);
CREATE TABLE realtime_heads (
 project_id uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,stream text NOT NULL CHECK(stream IN ('project','channel','board','session')),
 resource_id uuid NOT NULL,position bigint NOT NULL DEFAULT 0 CHECK(position BETWEEN 0 AND 9223372036854775806),
 replay_floor bigint NOT NULL DEFAULT 1 CHECK(replay_floor>=1 AND replay_floor<=position+1),
 PRIMARY KEY(project_id,stream,resource_id),CHECK(stream<>'project' OR resource_id=project_id)
);
CREATE TABLE realtime_events (
 id uuid PRIMARY KEY,project_id uuid NOT NULL,stream text NOT NULL,resource_id uuid NOT NULL,position bigint NOT NULL CHECK(position>0),
 kind text NOT NULL CHECK(length(kind) BETWEEN 1 AND 120),data jsonb NOT NULL CHECK(octet_length(data::text)<=261120),
 created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
 FOREIGN KEY(project_id,stream,resource_id) REFERENCES realtime_heads(project_id,stream,resource_id) ON DELETE CASCADE,
 UNIQUE(project_id,stream,resource_id,position)
);
CREATE INDEX realtime_events_retention ON realtime_events(created_at);
CREATE TABLE realtime_outbox (
 event_id uuid PRIMARY KEY REFERENCES realtime_events(id) ON DELETE CASCADE,project_id uuid NOT NULL,stream text NOT NULL,
 resource_id uuid NOT NULL,position bigint NOT NULL,created_at timestamptz NOT NULL DEFAULT clock_timestamp(),published_at timestamptz,
 FOREIGN KEY(project_id,stream,resource_id,position) REFERENCES realtime_events(project_id,stream,resource_id,position) ON DELETE CASCADE
);
CREATE INDEX realtime_outbox_pending ON realtime_outbox(created_at,event_id) WHERE published_at IS NULL;

-- Tenant policies are defense in depth beneath credential/membership checks.
-- Scoped bootstrap transactions (project creation and invite acceptance) use
-- the same project context, so they need no global tenant-table bypass.
DO $$ DECLARE t text; BEGIN
 FOREACH t IN ARRAY ARRAY['project_memberships','invitations','api_keys','sessions','runs','messages','events','steering','tool_invocations','approvals','audit_log','project_integrations','project_settings','pending_inputs','note_session_links','agent_queue_fairness','channels','chat_messages','chat_message_revisions','boards','board_columns','notes','note_revisions','note_comments','chat_note_links','command_receipts','collaboration_audit','realtime_heads','realtime_events','realtime_outbox'] LOOP
  EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
  IF t=ANY(ARRAY['chat_message_revisions','note_revisions','collaboration_audit','command_receipts','audit_log']) THEN
   EXECUTE format('CREATE POLICY tenant_read ON %I FOR SELECT USING(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid)',t);
   EXECUTE format('CREATE POLICY tenant_append ON %I FOR INSERT WITH CHECK(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid)',t);
  ELSE
   EXECUTE format('CREATE POLICY tenant_isolation ON %I USING(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid) WITH CHECK(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid)',t);
  END IF;
 END LOOP;
 FOREACH t IN ARRAY ARRAY['session_reads','chat_read_positions'] LOOP
  EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
  EXECUTE format('CREATE POLICY actor_tenant_isolation ON %I USING(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid AND user_id=nullif(current_setting(''app.user_id'',true),'''')::uuid) WITH CHECK(project_id=nullif(current_setting(''app.project_id'',true),'''')::uuid AND user_id=nullif(current_setting(''app.user_id'',true),'''')::uuid)',t);
 END LOOP;
END $$;
ALTER TABLE projects ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON projects USING(id=nullif(current_setting('app.project_id',true),'')::uuid) WITH CHECK(id=nullif(current_setting('app.project_id',true),'')::uuid);

CREATE FUNCTION starkbot_identity_refresh(credential uuid,kind text)
RETURNS TABLE(user_id uuid,scope text,project_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT s.user_id,'admin'::text,NULL::uuid FROM auth_sessions s JOIN users u ON u.id=s.user_id
 WHERE kind='session' AND s.id=credential AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp() AND u.disabled_at IS NULL
 UNION ALL
 SELECT k.user_id,k.scope,k.project_id FROM api_keys k JOIN users u ON u.id=k.user_id
 JOIN project_memberships m ON m.id=k.membership_id AND m.project_id=k.project_id AND m.user_id=k.user_id
 WHERE kind='api_key' AND k.id=credential AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp())
 AND m.status='active' AND m.version=k.membership_version AND u.disabled_at IS NULL
$$;
CREATE FUNCTION starkbot_authenticate(token text,kind text)
RETURNS TABLE(user_id uuid,credential_id uuid,credential_kind text,scope text,project_id uuid,csrf_hash text)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT a.user_id,s.id,kind,a.scope,a.project_id,s.csrf_hash FROM auth_sessions s
 CROSS JOIN LATERAL starkbot_identity_refresh(s.id,'session') a WHERE kind='session' AND s.token_hash=token
 UNION ALL
 SELECT a.user_id,k.id,kind,a.scope,a.project_id,''::text FROM api_keys k
 CROSS JOIN LATERAL starkbot_identity_refresh(k.id,'api_key') a WHERE kind='api_key' AND k.key_hash=token
$$;
CREATE FUNCTION starkbot_principal(credential uuid,kind text,tenant uuid)
RETURNS TABLE(project_id uuid,user_id uuid,membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,role text,scope text)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT tenant,a.user_id,m.id,m.version,credential,kind,m.role,a.scope
 FROM starkbot_identity_refresh(credential,kind) a JOIN project_memberships m ON m.user_id=a.user_id AND m.project_id=tenant
 WHERE m.status='active' AND (kind='session' OR a.project_id=tenant)
$$;
CREATE FUNCTION starkbot_lock_principal(credential uuid,kind text,tenant uuid)
RETURNS TABLE(project_id uuid,user_id uuid,membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,role text,scope text)
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 SELECT a.user_id INTO actor FROM starkbot_identity_refresh(credential,kind) a;
 IF actor IS NULL THEN RETURN; END IF;
 PERFORM 1 FROM users u WHERE u.id=actor FOR SHARE;
 IF kind='session' THEN PERFORM 1 FROM auth_sessions s WHERE s.id=credential FOR SHARE;
 ELSIF kind='api_key' THEN PERFORM 1 FROM api_keys k WHERE k.id=credential FOR SHARE;
 ELSE RETURN; END IF;
 PERFORM 1 FROM project_memberships m WHERE m.project_id=tenant AND m.user_id=actor FOR SHARE;
 RETURN QUERY SELECT p.* FROM starkbot_principal(credential,kind,tenant) p;
END $$;
CREATE FUNCTION starkbot_lock_identity(credential uuid,kind text)
RETURNS TABLE(user_id uuid,scope text,project_id uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 SELECT a.user_id INTO actor FROM starkbot_identity_refresh(credential,kind) a;
 IF actor IS NULL THEN RETURN; END IF;
 PERFORM 1 FROM users u WHERE u.id=actor FOR SHARE;
 IF kind='session' THEN PERFORM 1 FROM auth_sessions s WHERE s.id=credential FOR SHARE;
 ELSIF kind='api_key' THEN PERFORM 1 FROM api_keys k WHERE k.id=credential FOR SHARE;
 ELSE RETURN; END IF;
 RETURN QUERY SELECT a.* FROM starkbot_identity_refresh(credential,kind) a;
END $$;
-- This bounded-authority discovery helper is the only global project directory.
CREATE FUNCTION starkbot_projects(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,role text,membership_id uuid,membership_version bigint,repo text,source_kind text,created_at timestamptz,channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.name,m.role,m.id,m.version,p.repo,p.source_kind,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN project_memberships m ON m.user_id=a.user_id AND m.status='active'
 JOIN projects p ON p.id=m.project_id JOIN channels c ON c.project_id=p.id AND c.is_default
 WHERE kind='session' OR a.project_id=p.id ORDER BY p.created_at,p.id
$$;
CREATE FUNCTION starkbot_invitation_context(token text)
RETURNS TABLE(project_id uuid,project_name text,email text,role text,expires_at timestamptz)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.name,i.email,i.role,i.expires_at FROM invitations i JOIN projects p ON p.id=i.project_id
 WHERE i.token_hash=token AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at>clock_timestamp()
$$;

CREATE FUNCTION starkbot_session_timestamp() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN NEW.updated_at=clock_timestamp(); RETURN NEW; END $$;
CREATE TRIGGER sessions_timestamp BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION starkbot_session_timestamp();
CREATE FUNCTION starkbot_session_run_status() RETURNS trigger LANGUAGE plpgsql SET search_path=public,pg_temp AS $$
BEGIN UPDATE sessions SET run_status=NEW.status WHERE project_id=NEW.project_id AND id=NEW.session_id; RETURN NEW; END $$;
CREATE TRIGGER runs_session_status AFTER INSERT OR UPDATE OF status ON runs FOR EACH ROW EXECUTE FUNCTION starkbot_session_run_status();
-- A read-only predicate: no fence clearing, fabricated exits or host fallback.
CREATE FUNCTION starkbot_session_unresolved(target uuid,excluded_run uuid,excluded_call text) RETURNS boolean
LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT EXISTS(
  SELECT 1 FROM tool_invocations i JOIN runs r ON r.project_id=i.project_id AND r.id=i.run_id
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
CREATE FUNCTION starkbot_next_run() RETURNS TABLE(id uuid,project_id uuid,session_id uuid)
LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT r.id,r.project_id,r.session_id FROM runs r LEFT JOIN agent_queue_fairness f ON f.project_id=r.project_id
 WHERE r.status IN ('queued','running') ORDER BY f.served_at NULLS FIRST,r.created_at,r.id LIMIT 1
$$;
CREATE FUNCTION starkbot_next_input() RETURNS TABLE(id uuid,project_id uuid,session_id uuid)
LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.project_id,p.session_id FROM pending_inputs p JOIN sessions s ON s.project_id=p.project_id AND s.id=p.session_id
 LEFT JOIN agent_queue_fairness f ON f.project_id=p.project_id
 WHERE p.status='pending' AND NOT s.archived AND s.model IS NOT NULL
 AND EXISTS(SELECT 1 FROM project_integrations k WHERE k.project_id=p.project_id AND k.kind=s.provider AND k.revoked_at IS NULL)
 AND (NOT EXISTS(SELECT 1 FROM project_settings o WHERE o.project_id=p.project_id AND o.budget->>'monthly_token_limit' IS NOT NULL)
  OR COALESCE((SELECT sum(COALESCE((r.usage->>'input_tokens')::numeric,0)+COALESCE((r.usage->>'output_tokens')::numeric,0)) FROM runs r WHERE r.project_id=p.project_id AND r.created_at>=(date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')),0)
   < (SELECT (o.budget->>'monthly_token_limit')::numeric FROM project_settings o WHERE o.project_id=p.project_id))
 AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.project_id=p.project_id AND r.session_id=p.session_id AND r.status IN ('queued','running','awaiting_input'))
 AND NOT starkbot_session_unresolved(p.session_id,NULL,NULL)
 ORDER BY f.served_at NULLS FIRST,p.created_at,p.id LIMIT 1
$$;
-- Background helpers expose head hints only, never domain payloads or general SQL.
CREATE FUNCTION realtime_outbox_batch(max_rows integer)
RETURNS TABLE(event_id uuid,project_id uuid,stream text,resource_id uuid,"position" bigint)
LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp SET row_security=off AS $$
 SELECT o.event_id,o.project_id,o.stream,o.resource_id,o.position FROM realtime_outbox o WHERE o.published_at IS NULL
 ORDER BY o.created_at,o.event_id LIMIT greatest(1,least(max_rows,128))
$$;
CREATE FUNCTION realtime_outbox_delivered(ids uuid[]) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path=public,pg_temp SET row_security=off AS $$
 UPDATE realtime_outbox SET published_at=clock_timestamp() WHERE event_id IN(SELECT unnest(ids) LIMIT 128) AND published_at IS NULL
$$;
CREATE FUNCTION realtime_prune(max_streams integer) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp SET row_security=off AS $$
DECLARE h realtime_heads%ROWTYPE; boundary bigint; removed bigint;
BEGIN
 FOR h IN
  SELECT r.* FROM realtime_heads r WHERE EXISTS(
   SELECT 1 FROM realtime_events e WHERE e.project_id=r.project_id AND e.stream=r.stream AND e.resource_id=r.resource_id
   AND e.position=r.replay_floor AND e.created_at<clock_timestamp()-interval '7 days')
  ORDER BY r.project_id,r.stream,r.resource_id LIMIT greatest(1,least(max_streams,32)) FOR UPDATE OF r SKIP LOCKED
 LOOP
  SELECT COALESCE(min(e.position),h.position+1) INTO boundary FROM realtime_events e
  WHERE e.project_id=h.project_id AND e.stream=h.stream AND e.resource_id=h.resource_id AND e.created_at>=clock_timestamp()-interval '7 days';
  WITH expired AS(
   DELETE FROM realtime_events e WHERE e.project_id=h.project_id AND e.stream=h.stream AND e.resource_id=h.resource_id
   AND e.position<boundary AND e.position<h.replay_floor+1000 RETURNING e.position
  ) SELECT max(position) INTO removed FROM expired;
  IF removed IS NOT NULL THEN
   UPDATE realtime_heads SET replay_floor=removed+1 WHERE project_id=h.project_id AND stream=h.stream AND resource_id=h.resource_id;
  END IF;
 END LOOP;
 DELETE FROM realtime_outbox WHERE event_id IN(SELECT event_id FROM realtime_outbox WHERE published_at<clock_timestamp()-interval '1 day' ORDER BY published_at,event_id LIMIT 1000);
END $$;
