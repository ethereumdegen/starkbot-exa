-- REQUIRED: stop every old API/scheduler process before applying this migration,
-- and start only binaries with claim-time root input admission afterward. Locks
-- make this cutover transactional; they cannot prevent an old binary restarting.
-- Pre-cutover fence=0 roots were already appended to derived context. Their JSON
-- carries no durable message ID, so equality-based deletion could erase unrelated
-- accepted input. Reset affected caches instead, retaining all durable journals.
LOCK TABLE scheduler_lease, sessions, runs, messages, tool_invocations IN SHARE ROW EXCLUSIVE MODE;
DO $$
DECLARE affected_session uuid;
BEGIN
 FOR affected_session IN SELECT DISTINCT session_id FROM runs WHERE fence=0 LOOP
  IF EXISTS(SELECT 1 FROM runs WHERE session_id=affected_session AND fence>0 AND status IN ('queued','running','awaiting_input')) THEN
   RAISE EXCEPTION 'Root input admission cutover requires draining claimed runs in session %', affected_session USING ERRCODE='55000';
  END IF;
  IF starkbot_session_unresolved(affected_session,NULL,NULL)
   OR EXISTS(SELECT 1 FROM runs WHERE session_id=affected_session AND remote_job IS NOT NULL
    AND COALESCE(remote_job->>'phase','')<>'completed'
    AND COALESCE(remote_job#>>'{result,disposition}','') NOT IN ('remote_finished','remote_not_started'))
   OR EXISTS(
    SELECT 1 FROM messages m CROSS JOIN LATERAL jsonb_array_elements(COALESCE(m.message->'tool_calls','[]'::jsonb)) c
    WHERE m.session_id=affected_session AND m.message->>'role'='assistant'
    AND NOT EXISTS(SELECT 1 FROM messages result WHERE result.run_id=m.run_id AND result.message->>'role'='tool' AND result.message->>'tool_call_id'=c->>'id')
   ) THEN
   RAISE EXCEPTION 'Root input admission cutover requires reconciling unresolved tools in session %', affected_session USING ERRCODE='55000';
  END IF;
  UPDATE sessions SET context='[]'::jsonb WHERE id=affected_session;
 END LOOP;
END $$;
