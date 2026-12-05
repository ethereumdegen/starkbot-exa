-- A tool invocation's unresolved remote effect, the predicate `store::unresolved_run`
-- applies to a session's journal (unchanged), now also used to list a session's
-- unresolved operations so the user can resolve each one (or abandon them when the
-- bot's manager force-releases a checkout lease), and to settle exactly those
-- (`store::settle_invocation`). Unresolved: a result or recorded checkpoint result with
-- an unresolved disposition, or a remote job without a finished/not-started one, or an
-- indeterminate (or started non-read) call without a completed checkpoint whose result
-- is resolved. `remote_unknown_settled` counts as resolved.
CREATE VIEW unresolved_invocations AS
SELECT i.run_id, i.call_id, i.call, i.result, i.created_at,
       r.session_id, r.status AS run_status, r.error AS run_error, r.created_at AS run_created_at
  FROM tool_invocations i JOIN runs r ON r.id=i.run_id
 WHERE COALESCE(json_extract(i.result,'$.disposition'),'') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
    OR COALESCE(json_extract(i.checkpoint,'$.result.disposition'),'') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')
    OR (json_extract(i.result,'$.remote_job_id') IS NOT NULL AND COALESCE(json_extract(i.result,'$.disposition'),'') NOT IN ('remote_finished','remote_not_started'))
    OR (json_extract(i.checkpoint,'$.result.remote_job_id') IS NOT NULL AND COALESCE(json_extract(i.checkpoint,'$.result.disposition'),'') NOT IN ('remote_finished','remote_not_started'))
    OR ((i.state='indeterminate' OR (i.state='started' AND i.permission<>'read'))
     AND NOT (COALESCE(json_extract(i.checkpoint,'$.phase'),'')='completed' AND COALESCE(json_type(i.checkpoint,'$.result'),'')='object'
      AND COALESCE(json_extract(i.checkpoint,'$.result.disposition'),'') IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')));
