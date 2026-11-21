CREATE TABLE users (
 id uuid PRIMARY KEY, email text NOT NULL, display_name text NOT NULL, picture text,
 disabled_at timestamptz, created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE external_identities (
 user_id uuid NOT NULL REFERENCES users(id), issuer text NOT NULL, subject text NOT NULL,
 PRIMARY KEY(issuer,subject), UNIQUE(user_id,issuer)
);
CREATE TABLE organizations (
 id uuid PRIMARY KEY, name text NOT NULL CHECK(length(name) BETWEEN 1 AND 100),
 created_by uuid REFERENCES users(id), legacy boolean NOT NULL DEFAULT false,
 created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO organizations(id,name,legacy) VALUES('00000000-0000-0000-0000-000000000001','Legacy organization',true);
CREATE TABLE memberships (
 id uuid PRIMARY KEY, org_id uuid NOT NULL REFERENCES organizations(id), user_id uuid NOT NULL REFERENCES users(id),
 role text NOT NULL CHECK(role IN ('owner','admin','member','viewer')), version bigint NOT NULL DEFAULT 1 CHECK(version>0),
 status text NOT NULL DEFAULT 'active' CHECK(status IN ('active','removed')),
 created_at timestamptz NOT NULL DEFAULT now(), UNIQUE(org_id,user_id), UNIQUE(org_id,id)
);
CREATE TABLE auth_sessions (
 id uuid PRIMARY KEY, user_id uuid NOT NULL REFERENCES users(id), token_hash text NOT NULL UNIQUE,
 csrf_hash text NOT NULL, expires_at timestamptz NOT NULL, revoked_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE oauth_attempts (
 state_hash text PRIMARY KEY, browser_hash text NOT NULL, verifier text NOT NULL, nonce text NOT NULL,
 return_to text NOT NULL DEFAULT '/',
 expires_at timestamptz NOT NULL, created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE invitations (
 id uuid PRIMARY KEY, org_id uuid NOT NULL REFERENCES organizations(id), email text NOT NULL,
 role text NOT NULL CHECK(role IN ('admin','member','viewer')), token_hash text NOT NULL UNIQUE,
 created_by uuid NOT NULL REFERENCES users(id), expires_at timestamptz NOT NULL,
 accepted_at timestamptz, accepted_by uuid REFERENCES users(id), revoked_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now(), UNIQUE(org_id,id)
);
ALTER TABLE api_keys ADD COLUMN org_id uuid REFERENCES organizations(id), ADD COLUMN user_id uuid REFERENCES users(id),
 ADD COLUMN membership_id uuid, ADD COLUMN membership_version bigint, ADD COLUMN expires_at timestamptz;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_membership FOREIGN KEY(org_id,membership_id) REFERENCES memberships(org_id,id);
UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now());
ALTER TABLE api_keys DROP COLUMN owner;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_attributed CHECK(revoked_at IS NOT NULL OR (org_id IS NOT NULL AND user_id IS NOT NULL AND membership_id IS NOT NULL AND membership_version IS NOT NULL));
CREATE TABLE device_authorizations (
 id uuid PRIMARY KEY, device_hash text NOT NULL UNIQUE, user_code_hash text NOT NULL UNIQUE,
 expires_at timestamptz NOT NULL, last_polled_at timestamptz,
 approved_by uuid REFERENCES users(id), org_id uuid REFERENCES organizations(id),
 membership_version bigint, scope text CHECK(scope IN ('read','control','admin')), name text,
 key_id uuid REFERENCES api_keys(id), consumed_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now()
);
-- Key material is generated only when the device polls after approval, never persisted in plaintext.
CREATE INDEX auth_sessions_user ON auth_sessions(user_id);
CREATE INDEX invitations_org ON invitations(org_id);
CREATE INDEX memberships_user ON memberships(user_id) WHERE status='active';
