-- A harness that dies without finishing its run (killed, crashed, asleep) leaves it
-- `running`. The API marks such a run `abandoned` once its updated_at, refreshed by
-- every upload including the harness's heartbeat, is older than the staleness
-- threshold; abandoned runs are final like passed/failed/error.
ALTER TABLE eval_runs DROP CONSTRAINT eval_runs_status_check;
ALTER TABLE eval_runs ADD CONSTRAINT eval_runs_status_check
 CHECK (status IN ('running','passed','failed','error','abandoned'));
CREATE INDEX eval_runs_running ON eval_runs(project_id, updated_at) WHERE status='running';
