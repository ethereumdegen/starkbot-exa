CREATE TABLE realtime_heads (
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    stream text NOT NULL CHECK (stream IN ('org','channel','board','session')),
    resource_id uuid NOT NULL,
    position bigint NOT NULL DEFAULT 0 CHECK (position BETWEEN 0 AND 9223372036854775806),
    replay_floor bigint NOT NULL DEFAULT 1 CHECK (replay_floor >= 1 AND replay_floor <= position + 1),
    PRIMARY KEY (org_id,stream,resource_id),
    CHECK (stream <> 'org' OR resource_id = org_id)
);
CREATE TABLE realtime_events (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL,
    stream text NOT NULL,
    resource_id uuid NOT NULL,
    position bigint NOT NULL CHECK (position > 0),
    kind text NOT NULL CHECK (length(kind) BETWEEN 1 AND 120),
    data jsonb NOT NULL CHECK (octet_length(data::text) <= 261120),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (org_id,stream,resource_id) REFERENCES realtime_heads(org_id,stream,resource_id) ON DELETE CASCADE,
    UNIQUE (org_id,stream,resource_id,position)
);
CREATE INDEX realtime_events_retention ON realtime_events(created_at);
CREATE TABLE realtime_outbox (
    event_id uuid PRIMARY KEY REFERENCES realtime_events(id) ON DELETE CASCADE,
    org_id uuid NOT NULL,
    stream text NOT NULL,
    resource_id uuid NOT NULL,
    position bigint NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    published_at timestamptz,
    FOREIGN KEY (org_id,stream,resource_id,position) REFERENCES realtime_events(org_id,stream,resource_id,position) ON DELETE CASCADE
);
CREATE INDEX realtime_outbox_pending ON realtime_outbox(created_at,event_id) WHERE published_at IS NULL;

-- A pending-row scan, never an advancing sequence watermark: a transaction committing late
-- remains eligible. Multiple publishers may deliver the same harmless head hint.
-- These narrow background helpers expose no domain payload or general tenant bypass.
CREATE FUNCTION realtime_outbox_batch(max_rows integer)
RETURNS TABLE(event_id uuid,org_id uuid,stream text,resource_id uuid,"position" bigint)
LANGUAGE sql SECURITY DEFINER
SET search_path = public,pg_temp SET row_security = off
AS $$
    SELECT o.event_id,o.org_id,o.stream,o.resource_id,o.position
    FROM realtime_outbox o WHERE o.published_at IS NULL
    ORDER BY o.created_at,o.event_id LIMIT greatest(1,least(max_rows,128))
$$;
CREATE FUNCTION realtime_outbox_delivered(ids uuid[]) RETURNS void
LANGUAGE sql SECURITY DEFINER
SET search_path = public,pg_temp SET row_security = off
AS $$
    UPDATE realtime_outbox SET published_at = clock_timestamp()
    WHERE event_id IN (SELECT unnest(ids) LIMIT 128) AND published_at IS NULL
$$;

-- Replay history is retained for seven days; domain rows have independent lifetime.
-- Lock the same resource head as emit, prune only a prefix, and advance the explicit
-- floor atomically. A reader on an older snapshot sees both old floor and old events.
CREATE FUNCTION realtime_prune(max_streams integer) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public,pg_temp SET row_security = off
AS $$
DECLARE
    h realtime_heads%ROWTYPE;
    boundary bigint;
    removed bigint;
BEGIN
    FOR h IN
        SELECT r.* FROM realtime_heads r
        WHERE EXISTS (
            SELECT 1 FROM realtime_events e
            WHERE e.org_id=r.org_id AND e.stream=r.stream AND e.resource_id=r.resource_id
              AND e.position=r.replay_floor AND e.created_at < clock_timestamp()-interval '7 days'
        )
        ORDER BY r.org_id,r.stream,r.resource_id
        LIMIT greatest(1,least(max_streams,32)) FOR UPDATE OF r SKIP LOCKED
    LOOP
        SELECT coalesce(min(e.position),h.position+1) INTO boundary
        FROM realtime_events e
        WHERE e.org_id=h.org_id AND e.stream=h.stream AND e.resource_id=h.resource_id
          AND e.created_at >= clock_timestamp()-interval '7 days';
        WITH expired AS (
            DELETE FROM realtime_events e
            WHERE e.org_id=h.org_id AND e.stream=h.stream AND e.resource_id=h.resource_id
              AND e.position < boundary AND e.position < h.replay_floor+1000
            RETURNING e.position
        ) SELECT max(position) INTO removed FROM expired;
        IF removed IS NOT NULL THEN
            UPDATE realtime_heads SET replay_floor=removed+1
            WHERE org_id=h.org_id AND stream=h.stream AND resource_id=h.resource_id;
        END IF;
    END LOOP;
    DELETE FROM realtime_outbox WHERE event_id IN (
        SELECT event_id FROM realtime_outbox
        WHERE published_at < clock_timestamp()-interval '1 day'
        ORDER BY published_at,event_id LIMIT 1000
    );
END
$$;
