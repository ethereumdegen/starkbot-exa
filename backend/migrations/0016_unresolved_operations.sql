-- One tool invocation's unresolved remote effect, the predicate starkbot_unresolved_run
-- applies to a session's journal (unchanged), now also used to list a session's
-- unresolved operations so the user can resolve each one (or abandon them when the
-- bot's owner or an admin force-releases a checkout lease).
CREATE FUNCTION starkbot_invocation_unresolved(i tool_invocations) RETURNS boolean
LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT COALESCE(i.result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
   OR COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
   OR (i.result->>'remote_job_id' IS NOT NULL AND COALESCE(i.result->>'disposition','') NOT IN ('remote_finished','remote_not_started'))
   OR (i.checkpoint#>>'{result,remote_job_id}' IS NOT NULL AND COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('remote_finished','remote_not_started'))
   OR ((i.state='indeterminate' OR (i.state='started' AND i.permission<>'read'))
    AND NOT (COALESCE(i.checkpoint->>'phase','')='completed' AND COALESCE(jsonb_typeof(i.checkpoint->'result'),'')='object'
     AND COALESCE(i.checkpoint#>>'{result,disposition}','') IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')))
$$;
CREATE OR REPLACE FUNCTION starkbot_unresolved_run(target uuid,excluded_run uuid,excluded_call text) RETURNS uuid
LANGUAGE sql STABLE SET search_path=public,pg_temp AS $$
 SELECT i.run_id FROM tool_invocations i JOIN runs r ON r.project_id=i.project_id AND r.id=i.run_id
  WHERE r.session_id=target AND (excluded_run IS NULL OR i.run_id<>excluded_run OR i.call_id<>excluded_call)
  AND COALESCE(starkbot_invocation_unresolved(i),false)
  ORDER BY r.created_at DESC,r.id LIMIT 1
$$;
