CREATE TABLE api_keys (
    id uuid PRIMARY KEY,
    owner text NOT NULL DEFAULT 'owner',
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    key_hash text NOT NULL UNIQUE,
    scope text NOT NULL CHECK (scope IN ('read', 'control', 'admin')),
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);
CREATE TABLE sessions (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    repo text NOT NULL,
    provider text NOT NULL,
    model text NOT NULL,
    workspace_id uuid UNIQUE,
    branch text,
    policy jsonb NOT NULL,
    context jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX sessions_owner_page ON sessions(owner, created_at, id);
CREATE TABLE runs (
    id uuid PRIMARY KEY,
    session_id uuid NOT NULL REFERENCES sessions(id),
    owner text NOT NULL,
    status text NOT NULL CHECK (status IN ('queued','running','awaiting_input','succeeded','failed','cancelled')),
    final_text text NOT NULL DEFAULT '',
    error text,
    usage jsonb NOT NULL DEFAULT '{"input_tokens":0,"output_tokens":0}',
    remote_job jsonb,
    cancel_requested boolean NOT NULL DEFAULT false,
    fence bigint NOT NULL DEFAULT 0,
    event_bytes bigint NOT NULL DEFAULT 0,
    output_limited boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX runs_one_active_session ON runs(session_id) WHERE status IN ('queued','running','awaiting_input');
CREATE INDEX runs_queue ON runs(created_at, id) WHERE status IN ('queued','running');
CREATE INDEX runs_session_page ON runs(session_id,created_at,id);
CREATE TABLE messages (
    id bigserial PRIMARY KEY,
    session_id uuid NOT NULL REFERENCES sessions(id),
    run_id uuid NOT NULL REFERENCES runs(id),
    message jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX messages_session_page ON messages(session_id,id);
CREATE UNIQUE INDEX messages_tool_result ON messages(run_id,(message->>'tool_call_id')) WHERE message->>'role' = 'tool';
CREATE TABLE events (
    id bigserial PRIMARY KEY,
    run_id uuid NOT NULL REFERENCES runs(id),
    kind text NOT NULL,
    data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX events_run_page ON events(run_id,id);
CREATE TABLE steering (
    id bigserial PRIMARY KEY,
    run_id uuid NOT NULL REFERENCES runs(id),
    message text NOT NULL,
    consumed boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX steering_pending ON steering(run_id,id) WHERE NOT consumed;
CREATE TABLE tool_invocations (
    run_id uuid NOT NULL REFERENCES runs(id),
    call_id text NOT NULL,
    call jsonb NOT NULL,
    digest text NOT NULL,
    permission text NOT NULL,
    state text NOT NULL CHECK (state IN ('prepared','started','completed','indeterminate')),
    checkpoint jsonb,
    result jsonb,
    fence bigint NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(run_id,call_id)
);
CREATE TABLE approvals (
    id uuid PRIMARY KEY,
    run_id uuid NOT NULL REFERENCES runs(id),
    call_id text NOT NULL,
    tool_call jsonb NOT NULL,
    digest text NOT NULL,
    binding jsonb NOT NULL,
    status text NOT NULL CHECK(status IN ('pending','approved','denied','expired','consumed')),
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(run_id,call_id),
    FOREIGN KEY(run_id,call_id) REFERENCES tool_invocations(run_id,call_id)
);
CREATE TABLE scheduler_lease (
    singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
    holder uuid,
    token bigint NOT NULL DEFAULT 0,
    run_id uuid REFERENCES runs(id),
    expires_at timestamptz NOT NULL DEFAULT '-infinity'
);
INSERT INTO scheduler_lease(singleton) VALUES (true);
CREATE TABLE audit_log (
    id bigserial PRIMARY KEY,
    owner text NOT NULL,
    action text NOT NULL,
    resource_id uuid NOT NULL,
    data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX audit_owner_page ON audit_log(owner,id);
