-- Session read markers are actor-private HTTP state. Older servers also copied
-- them into the organization replay stream; remove those historical disclosures.
-- As with realtime_prune, lock the stream head, remove a contiguous prefix, and
-- move its floor atomically. Deleting individual events would leave replay gaps.
-- Outbox rows cascade with their events. Domain journals, private read markers,
-- other streams, and public events after the last disclosure are not changed.
DO $$
DECLARE
    h realtime_heads%ROWTYPE;
    last_private bigint;
BEGIN
    FOR h IN
        SELECT r.* FROM realtime_heads r
        WHERE r.stream='org' AND EXISTS (
            SELECT 1 FROM realtime_events e
            WHERE e.org_id=r.org_id AND e.stream=r.stream AND e.resource_id=r.resource_id
              AND e.kind='session.read'
        )
        ORDER BY r.org_id,r.stream,r.resource_id FOR UPDATE OF r
    LOOP
        -- Re-read after acquiring the same lock used by emit and retention.
        SELECT max(e.position) INTO last_private FROM realtime_events e
        WHERE e.org_id=h.org_id AND e.stream=h.stream AND e.resource_id=h.resource_id
          AND e.kind='session.read';
        IF last_private IS NOT NULL THEN
            DELETE FROM realtime_events e
            WHERE e.org_id=h.org_id AND e.stream=h.stream AND e.resource_id=h.resource_id
              AND e.position<=last_private;
            UPDATE realtime_heads SET replay_floor=greatest(replay_floor,last_private+1)
            WHERE org_id=h.org_id AND stream=h.stream AND resource_id=h.resource_id;
        END IF;
    END LOOP;
END
$$;
