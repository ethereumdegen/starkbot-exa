CREATE TABLE channels (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 100),
    created_by uuid REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (org_id,id), UNIQUE (org_id,name)
);
CREATE INDEX channels_directory ON channels(org_id,created_at,id);
INSERT INTO channels(id,org_id,name,created_by) SELECT gen_random_uuid(),id,'General',created_by FROM organizations;
CREATE TABLE chat_messages (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    author_id uuid NOT NULL REFERENCES users(id),
    body text NOT NULL CHECK (length(body) <= 32000),
    reply_to uuid,
    version bigint NOT NULL DEFAULT 1 CHECK(version > 0),
    position bigint NOT NULL CHECK(position > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    edited_at timestamptz,
    deleted_at timestamptz,
    UNIQUE(org_id,id), UNIQUE(org_id,channel_id,id),
    UNIQUE(org_id,channel_id,position),
    FOREIGN KEY(org_id,channel_id) REFERENCES channels(org_id,id),
    FOREIGN KEY(org_id,channel_id,reply_to) REFERENCES chat_messages(org_id,channel_id,id)
);
CREATE INDEX chat_messages_page ON chat_messages(org_id,channel_id,position DESC);
CREATE INDEX chat_messages_reply ON chat_messages(org_id,reply_to,position);
CREATE INDEX chat_messages_search ON chat_messages USING gin(to_tsvector('simple',body)) WHERE deleted_at IS NULL;
CREATE TABLE chat_message_revisions (
    org_id uuid NOT NULL,
    message_id uuid NOT NULL,
    version bigint NOT NULL,
    body text NOT NULL,
    actor_id uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(org_id,message_id,version),
    FOREIGN KEY(org_id,message_id) REFERENCES chat_messages(org_id,id)
);
CREATE TABLE chat_read_positions (
    org_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    user_id uuid NOT NULL,
    position bigint NOT NULL CHECK(position >= 0),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(org_id,channel_id,user_id),
    FOREIGN KEY(org_id,channel_id) REFERENCES channels(org_id,id),
    FOREIGN KEY(org_id,user_id) REFERENCES memberships(org_id,user_id)
);
CREATE TABLE boards (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 100),
    version bigint NOT NULL DEFAULT 1,
    created_by uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(org_id,id)
);
CREATE INDEX boards_directory ON boards(org_id,created_at,id);
CREATE TABLE board_columns (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL,
    board_id uuid NOT NULL,
    name text NOT NULL CHECK(length(btrim(name)) BETWEEN 1 AND 100),
    rank bigint NOT NULL,
    version bigint NOT NULL DEFAULT 1,
    UNIQUE(org_id,id), UNIQUE(org_id,board_id,id),
    FOREIGN KEY(org_id,board_id) REFERENCES boards(org_id,id)
);
CREATE INDEX board_columns_order ON board_columns(org_id,board_id,rank,id);
CREATE TABLE notes (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL,
    board_id uuid NOT NULL,
    column_id uuid NOT NULL,
    title text NOT NULL CHECK(length(btrim(title)) BETWEEN 1 AND 300),
    body text NOT NULL DEFAULT '' CHECK(length(body) <= 64000),
    color text NOT NULL DEFAULT 'yellow' CHECK(length(color) BETWEEN 1 AND 32),
    x double precision NOT NULL DEFAULT 0 CHECK(x BETWEEN -1000000 AND 1000000),
    y double precision NOT NULL DEFAULT 0 CHECK(y BETWEEN -1000000 AND 1000000),
    width double precision NOT NULL DEFAULT 240 CHECK(width BETWEEN 80 AND 4000),
    height double precision NOT NULL DEFAULT 160 CHECK(height BETWEEN 60 AND 4000),
    rank bigint NOT NULL,
    version bigint NOT NULL DEFAULT 1 CHECK(version>0),
    placement_version bigint NOT NULL DEFAULT 1 CHECK(placement_version>0),
    assignee_id uuid,
    due_date date,
    labels jsonb NOT NULL DEFAULT '[]' CHECK(jsonb_typeof(labels)='array'),
    checklist jsonb NOT NULL DEFAULT '[]' CHECK(jsonb_typeof(checklist)='array'),
    archived boolean NOT NULL DEFAULT false,
    created_by uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(org_id,id), UNIQUE(org_id,board_id,id),
    FOREIGN KEY(org_id,board_id) REFERENCES boards(org_id,id),
    FOREIGN KEY(org_id,board_id,column_id) REFERENCES board_columns(org_id,board_id,id),
    FOREIGN KEY(org_id,assignee_id) REFERENCES memberships(org_id,user_id)
);
CREATE INDEX notes_board_order ON notes(org_id,board_id,column_id,rank,id);
CREATE INDEX notes_board_page ON notes(org_id,board_id,created_at DESC,id DESC);
CREATE TABLE note_revisions (
    org_id uuid NOT NULL,
    note_id uuid NOT NULL,
    version bigint NOT NULL,
    placement_version bigint NOT NULL,
    snapshot jsonb NOT NULL,
    actor_id uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(org_id,note_id,version,placement_version),
    FOREIGN KEY(org_id,note_id) REFERENCES notes(org_id,id)
);
CREATE TABLE note_comments (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL,
    note_id uuid NOT NULL,
    author_id uuid NOT NULL REFERENCES users(id),
    body text NOT NULL CHECK(length(btrim(body)) BETWEEN 1 AND 32000),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(org_id,id),
    FOREIGN KEY(org_id,note_id) REFERENCES notes(org_id,id)
);
CREATE INDEX note_comments_page ON note_comments(org_id,note_id,created_at,id);
CREATE TABLE chat_note_links (
    org_id uuid NOT NULL,
    note_id uuid NOT NULL,
    chat_message_id uuid NOT NULL,
    created_by uuid NOT NULL REFERENCES users(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(org_id,note_id,chat_message_id),
    FOREIGN KEY(org_id,note_id) REFERENCES notes(org_id,id),
    FOREIGN KEY(org_id,chat_message_id) REFERENCES chat_messages(org_id,id)
);
-- note_session_links is added by 0005 after sessions acquire org_id.
CREATE TABLE command_receipts (
    org_id uuid NOT NULL REFERENCES organizations(id),
    actor_id uuid NOT NULL REFERENCES users(id),
    command_id uuid NOT NULL,
    request_digest text NOT NULL,
    result jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(org_id,actor_id,command_id)
);
CREATE TABLE collaboration_audit (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    actor_id uuid NOT NULL REFERENCES users(id),
    credential_id uuid NOT NULL,
    action text NOT NULL,
    resource_id uuid NOT NULL,
    data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX collaboration_audit_org ON collaboration_audit(org_id,created_at,id);
