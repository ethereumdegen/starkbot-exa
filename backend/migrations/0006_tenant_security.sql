-- Runtime connects as a separate non-owner, NOSUPERUSER NOBYPASSRLS role. Table owners
-- are reserved for migration/operator use; SECURITY DEFINER helpers below are intentionally narrow.
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
ALTER TABLE memberships ADD UNIQUE(org_id,id,user_id);
ALTER TABLE api_keys ADD CONSTRAINT api_keys_actor FOREIGN KEY(org_id,membership_id,user_id) REFERENCES memberships(org_id,id,user_id);
ALTER TABLE runs ADD CONSTRAINT runs_actor FOREIGN KEY(org_id,membership_id,user_id) REFERENCES memberships(org_id,id,user_id);
ALTER TABLE pending_inputs ADD CONSTRAINT pending_inputs_actor FOREIGN KEY(org_id,membership_id,user_id) REFERENCES memberships(org_id,id,user_id);
ALTER TABLE steering ADD CONSTRAINT steering_actor FOREIGN KEY(org_id,membership_id,user_id) REFERENCES memberships(org_id,id,user_id);
ALTER TABLE approvals ADD CONSTRAINT approvals_actor FOREIGN KEY(org_id,approver_membership_id,resolved_by) REFERENCES memberships(org_id,id,user_id);

DO $$ DECLARE t text; BEGIN
 FOREACH t IN ARRAY ARRAY['memberships','invitations','api_keys','legacy_owner_organizations','sessions','runs','messages','events','steering','tool_invocations','approvals','audit_log','org_integrations','projects','org_settings','pending_inputs','note_session_links','agent_queue_fairness','channels','chat_messages','chat_message_revisions','chat_read_positions','boards','board_columns','notes','note_revisions','note_comments','chat_note_links','command_receipts','collaboration_audit','realtime_heads','realtime_events','realtime_outbox'] LOOP
  EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
  IF t = ANY(ARRAY['chat_message_revisions','note_revisions','collaboration_audit','command_receipts','audit_log']) THEN
   EXECUTE format('CREATE POLICY tenant_read ON %I FOR SELECT USING (org_id = nullif(current_setting(''starkbot.org_id'',true),'''')::uuid)',t);
   EXECUTE format('CREATE POLICY tenant_append ON %I FOR INSERT WITH CHECK (org_id = nullif(current_setting(''starkbot.org_id'',true),'''')::uuid)',t);
  ELSE
   EXECUTE format('CREATE POLICY tenant_isolation ON %I USING (org_id = nullif(current_setting(''starkbot.org_id'',true),'''')::uuid) WITH CHECK (org_id = nullif(current_setting(''starkbot.org_id'',true),'''')::uuid)',t);
  END IF;
 END LOOP;
END $$;
ALTER TABLE organizations ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON organizations USING(id=nullif(current_setting('starkbot.org_id',true),'')::uuid) WITH CHECK(id=nullif(current_setting('starkbot.org_id',true),'')::uuid);

-- Read cursors are private to the actor even within a shared organization.
ALTER TABLE session_reads ENABLE ROW LEVEL SECURITY;
CREATE POLICY actor_tenant_isolation ON session_reads
 USING(org_id=nullif(current_setting('starkbot.org_id',true),'')::uuid
       AND user_id=nullif(current_setting('starkbot.user_id',true),'')::uuid)
 WITH CHECK(org_id=nullif(current_setting('starkbot.org_id',true),'')::uuid
       AND user_id=nullif(current_setting('starkbot.user_id',true),'')::uuid);

CREATE FUNCTION starkbot_identity_refresh(credential uuid,kind text)
RETURNS TABLE(user_id uuid,scope text,org_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT s.user_id,'admin'::text,NULL::uuid FROM auth_sessions s JOIN users u ON u.id=s.user_id
 WHERE kind='session' AND s.id=credential AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp() AND u.disabled_at IS NULL
 UNION ALL
 SELECT k.user_id,k.scope,k.org_id FROM api_keys k JOIN users u ON u.id=k.user_id
 JOIN memberships m ON m.id=k.membership_id AND m.org_id=k.org_id AND m.user_id=k.user_id
 WHERE kind='api_key' AND k.id=credential AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp())
 AND m.status='active' AND m.version=k.membership_version AND u.disabled_at IS NULL
$$;
CREATE FUNCTION starkbot_authenticate(token text,kind text)
RETURNS TABLE(user_id uuid,credential_id uuid,credential_kind text,scope text,org_id uuid,csrf_hash text)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT a.user_id,s.id,kind,a.scope,a.org_id,s.csrf_hash FROM auth_sessions s
 CROSS JOIN LATERAL starkbot_identity_refresh(s.id,'session') a WHERE kind='session' AND s.token_hash=token
 UNION ALL
 SELECT a.user_id,k.id,kind,a.scope,a.org_id,''::text FROM api_keys k
 CROSS JOIN LATERAL starkbot_identity_refresh(k.id,'api_key') a WHERE kind='api_key' AND k.key_hash=token
$$;
CREATE FUNCTION starkbot_principal(credential uuid,kind text,tenant uuid)
RETURNS TABLE(org_id uuid,user_id uuid,membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,role text,scope text)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT tenant,a.user_id,m.id,m.version,credential,kind,m.role,a.scope
 FROM starkbot_identity_refresh(credential,kind) a JOIN memberships m ON m.user_id=a.user_id AND m.org_id=tenant
 WHERE m.status='active' AND (kind='session' OR a.org_id=tenant)
$$;
CREATE FUNCTION starkbot_lock_principal(credential uuid,kind text,tenant uuid)
RETURNS TABLE(org_id uuid,user_id uuid,membership_id uuid,membership_version bigint,credential_id uuid,credential_kind text,role text,scope text)
LANGUAGE plpgsql SECURITY DEFINER SET search_path=public,pg_temp AS $$
DECLARE actor uuid;
BEGIN
 -- Fixed lock order: user, credential, membership. Checks are rerun after waiting.
 SELECT a.user_id INTO actor FROM starkbot_identity_refresh(credential,kind) a;
 IF actor IS NULL THEN RETURN; END IF;
 PERFORM 1 FROM users u WHERE u.id=actor FOR SHARE;
 IF kind='session' THEN PERFORM 1 FROM auth_sessions s WHERE s.id=credential FOR SHARE;
 ELSIF kind='api_key' THEN PERFORM 1 FROM api_keys k WHERE k.id=credential FOR SHARE;
 ELSE RETURN; END IF;
 PERFORM 1 FROM memberships m WHERE m.org_id=tenant AND m.user_id=actor FOR SHARE;
 RETURN QUERY SELECT p.* FROM starkbot_principal(credential,kind,tenant) p;
END $$;
CREATE FUNCTION starkbot_lock_identity(credential uuid,kind text)
RETURNS TABLE(user_id uuid,scope text,org_id uuid)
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
CREATE FUNCTION starkbot_organizations(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,role text,membership_id uuid,membership_version bigint)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT o.id,o.name,m.role,m.id,m.version FROM starkbot_identity_refresh(credential,kind) a
 JOIN memberships m ON m.user_id=a.user_id AND m.status='active' JOIN organizations o ON o.id=m.org_id
 WHERE kind='session' OR a.org_id=o.id ORDER BY o.created_at,o.id
$$;
CREATE FUNCTION starkbot_invitation_context(token text)
RETURNS TABLE(org_id uuid,org_name text,email text,role text,expires_at timestamptz)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT o.id,o.name,i.email,i.role,i.expires_at FROM invitations i JOIN organizations o ON o.id=i.org_id
 WHERE i.token_hash=token AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at>clock_timestamp()
$$;
