-- A write/edit left unresolved by a run that has ended is settled by reading its file
-- back (never re-dispatched). `remote_unknown_settled` records a file holding neither
-- the mutation's result nor the original it expected: nothing is in flight any more,
-- so it is resolved like `remote_finished`/`remote_not_started`.
-- `starkbot_unresolved_run` names the newest run of a session with an unresolved remote
-- effect (the run to reconcile); `starkbot_session_unresolved` keeps its contract.
CREATE FUNCTION starkbot_unresolved_run(target uuid,excluded_run uuid,excluded_call text) RETURNS uuid
LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT i.run_id FROM tool_invocations i JOIN runs r ON r.project_id=i.project_id AND r.id=i.run_id
  WHERE r.session_id=target AND (excluded_run IS NULL OR i.run_id<>excluded_run OR i.call_id<>excluded_call)
  AND (COALESCE(i.result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
   OR COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
   OR (i.result->>'remote_job_id' IS NOT NULL AND COALESCE(i.result->>'disposition','') NOT IN ('remote_finished','remote_not_started'))
   OR (i.checkpoint#>>'{result,remote_job_id}' IS NOT NULL AND COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('remote_finished','remote_not_started'))
   OR ((i.state='indeterminate' OR (i.state='started' AND i.permission<>'read'))
    AND NOT (COALESCE(i.checkpoint->>'phase','')='completed' AND COALESCE(jsonb_typeof(i.checkpoint->'result'),'')='object'
     AND COALESCE(i.checkpoint#>>'{result,disposition}','') IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled'))))
  ORDER BY r.created_at DESC,r.id LIMIT 1
$$;
CREATE OR REPLACE FUNCTION starkbot_session_unresolved(target uuid,excluded_run uuid,excluded_call text) RETURNS boolean
LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT starkbot_unresolved_run(target,excluded_run,excluded_call) IS NOT NULL
$$;
