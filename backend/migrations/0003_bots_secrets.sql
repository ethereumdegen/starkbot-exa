-- Bot-first tenancy. Existing projects become compatibility bots and remain usable.
CREATE TABLE bots (
    id uuid PRIMARY KEY,
    name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 100),
    color text NOT NULL CHECK(color ~ '^#[0-9A-Fa-f]{6}$'),
    created_by uuid REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE bot_memberships (
    id uuid PRIMARY KEY,
    bot_id uuid NOT NULL REFERENCES bots(id),
    user_id uuid NOT NULL REFERENCES users(id),
    role text NOT NULL CHECK(role IN ('admin','member','viewer')),
    version bigint NOT NULL DEFAULT 1 CHECK(version>0),
    status text NOT NULL DEFAULT 'active' CHECK(status IN ('active','removed')),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(bot_id,user_id),
    UNIQUE(bot_id,id)
);
CREATE INDEX bot_memberships_user ON bot_memberships(user_id) WHERE status='active';
ALTER TABLE projects ADD COLUMN bot_id uuid REFERENCES bots(id);
ALTER TABLE projects ADD COLUMN is_agent_context boolean NOT NULL DEFAULT false;
CREATE INDEX projects_bot ON projects(bot_id) WHERE bot_id IS NOT NULL;
CREATE UNIQUE INDEX projects_one_agent_context ON projects(bot_id) WHERE bot_id IS NOT NULL AND is_agent_context;

-- Preserve the old project directory as one bot per existing project.
INSERT INTO bots(id,name,color,created_by)
SELECT p.id,p.name,'#7c9cff',p.created_by FROM projects p
ON CONFLICT (id) DO NOTHING;
UPDATE projects SET bot_id=id,is_agent_context=true WHERE bot_id IS NULL;
INSERT INTO bot_memberships(id,bot_id,user_id,role,version,status)
SELECT gen_random_uuid(),p.bot_id,m.user_id,m.role,m.version,m.status
FROM projects p JOIN project_memberships m ON m.project_id=p.id
WHERE p.is_agent_context
ON CONFLICT (bot_id,user_id) DO UPDATE SET role=EXCLUDED.role,version=EXCLUDED.version,status=EXCLUDED.status;

CREATE TABLE secret_vaults (
    id uuid PRIMARY KEY,
    owner_user_id uuid NOT NULL UNIQUE REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE secret_entries (
    id uuid PRIMARY KEY,
    vault_id uuid NOT NULL REFERENCES secret_vaults(id),
    name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 200),
    ciphertext text NOT NULL,
    metadata jsonb NOT NULL DEFAULT '{}',
    key_version bigint NOT NULL DEFAULT 1 CHECK(key_version>0),
    created_by uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz,
    UNIQUE(vault_id,name)
);
CREATE INDEX secret_entries_vault ON secret_entries(vault_id) WHERE revoked_at IS NULL;
CREATE TABLE bot_secret_grants (
    id uuid PRIMARY KEY,
    vault_id uuid NOT NULL REFERENCES secret_vaults(id),
    bot_id uuid NOT NULL REFERENCES bots(id),
    scope text NOT NULL CHECK(scope IN ('metadata','use')),
    granted_by uuid NOT NULL REFERENCES users(id),
    expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz,
    UNIQUE(vault_id,bot_id)
);
CREATE TABLE secret_access_audit (
    id uuid PRIMARY KEY,
    vault_id uuid NOT NULL REFERENCES secret_vaults(id),
    secret_id uuid REFERENCES secret_entries(id),
    bot_id uuid REFERENCES bots(id),
    user_id uuid REFERENCES users(id),
    project_id uuid REFERENCES projects(id),
    run_id uuid,
    operation text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE bots ENABLE ROW LEVEL SECURITY;
ALTER TABLE bot_memberships ENABLE ROW LEVEL SECURITY;
ALTER TABLE secret_vaults ENABLE ROW LEVEL SECURITY;
ALTER TABLE secret_entries ENABLE ROW LEVEL SECURITY;
ALTER TABLE bot_secret_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE secret_access_audit ENABLE ROW LEVEL SECURITY;
CREATE POLICY bot_directory ON bots
USING(EXISTS(SELECT 1 FROM bot_memberships m WHERE m.bot_id=bots.id AND m.user_id=nullif(current_setting('app.user_id',true),'')::uuid AND m.status='active'))
WITH CHECK(created_by=nullif(current_setting('app.user_id',true),'')::uuid);
CREATE POLICY bot_membership_owner ON bot_memberships
USING(user_id=nullif(current_setting('app.user_id',true),'')::uuid)
WITH CHECK(user_id=nullif(current_setting('app.user_id',true),'')::uuid);
CREATE POLICY vault_owner ON secret_vaults
USING(owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid)
WITH CHECK(owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid);
CREATE POLICY secret_owner ON secret_entries
USING(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=secret_entries.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid))
WITH CHECK(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=secret_entries.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid));
CREATE POLICY grant_owner ON bot_secret_grants
USING(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=bot_secret_grants.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid))
WITH CHECK(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=bot_secret_grants.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid));
CREATE POLICY audit_owner ON secret_access_audit
USING(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=secret_access_audit.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid))
WITH CHECK(EXISTS(SELECT 1 FROM secret_vaults v WHERE v.id=secret_access_audit.vault_id AND v.owner_user_id=nullif(current_setting('app.user_id',true),'')::uuid));

CREATE FUNCTION starkbot_bots(credential uuid,kind text)
RETURNS TABLE(id uuid,name text,color text,role text,agent_project_id uuid,agent_project_name text,agent_repo text,agent_source_kind text,agent_created_at timestamptz,agent_channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT b.id,b.name,b.color,bm.role,p.id,p.name,p.repo,p.source_kind,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.user_id=a.user_id AND bm.status='active'
 JOIN bots b ON b.id=bm.bot_id
 JOIN projects p ON p.bot_id=b.id AND p.is_agent_context
 JOIN channels c ON c.project_id=p.id AND c.is_default
 WHERE kind='session' OR a.project_id=p.id
 ORDER BY b.created_at,b.id
$$;
CREATE FUNCTION starkbot_bot_authority(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(bot_id uuid,role text,agent_project_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT b.id,bm.role,p.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active'
 JOIN bots b ON b.id=bm.bot_id
 JOIN projects p ON p.bot_id=b.id AND p.is_agent_context
 WHERE kind='session' OR a.project_id=p.id
$$;
CREATE FUNCTION starkbot_bot_projects(credential uuid,kind text,target_bot uuid)
RETURNS TABLE(id uuid,name text,role text,repo text,source_kind text,created_at timestamptz,channel_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=public,pg_temp AS $$
 SELECT p.id,p.name,COALESCE(pm.role,bm.role),p.repo,p.source_kind,p.created_at,c.id
 FROM starkbot_identity_refresh(credential,kind) a
 JOIN bot_memberships bm ON bm.bot_id=target_bot AND bm.user_id=a.user_id AND bm.status='active'
 JOIN projects agent ON agent.bot_id=target_bot AND agent.is_agent_context
 JOIN projects p ON p.bot_id=target_bot AND NOT p.is_agent_context
 JOIN channels c ON c.project_id=p.id AND c.is_default
 LEFT JOIN project_memberships pm ON pm.project_id=p.id AND pm.user_id=a.user_id AND pm.status='active'
 WHERE kind='session' OR a.project_id=agent.id
 ORDER BY p.created_at,p.id
$$;

-- Copy the restricted runtime role privileges already granted on projects.
DO $$
DECLARE existing record; target text;
BEGIN
 FOR existing IN SELECT DISTINCT grantee,privilege_type
   FROM information_schema.role_table_grants
   WHERE table_schema='public' AND table_name='projects'
     AND privilege_type IN ('SELECT','INSERT','UPDATE','DELETE') AND grantee<>'PUBLIC'
 LOOP
   FOREACH target IN ARRAY ARRAY['bots','bot_memberships','secret_vaults','secret_entries','bot_secret_grants','secret_access_audit']
   LOOP
     EXECUTE format('GRANT %s ON TABLE public.%I TO %I',existing.privilege_type,target,existing.grantee);
   END LOOP;
 END LOOP;
END $$;
