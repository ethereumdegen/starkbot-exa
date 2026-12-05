-- Secrets Store use by bots: each injection of a secret into an approved shell call is
-- audited with the tool call and the approval that allowed it (`user_id` is the
-- approver). A run's audited secrets also rejoin its redaction set when it resumes.
ALTER TABLE secret_access_audit ADD COLUMN call_id TEXT;
ALTER TABLE secret_access_audit ADD COLUMN approval_id TEXT;
CREATE INDEX secret_access_audit_run ON secret_access_audit(run_id) WHERE run_id IS NOT NULL;
