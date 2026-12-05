-- Auto mode: a standing exact-action approval by the member who enabled it. While their
-- authority holds, the session's requested permissions run without per-call approval.
ALTER TABLE sessions
 ADD COLUMN auto_approve boolean NOT NULL DEFAULT false,
 ADD COLUMN auto_approved_by uuid REFERENCES users(id),
 ADD COLUMN auto_approver_membership_id uuid,
 ADD COLUMN auto_approver_membership_version bigint,
 ADD COLUMN auto_approver_credential_id uuid,
 ADD COLUMN auto_approver_credential_kind text,
 ADD CONSTRAINT sessions_auto_approver CHECK(auto_approve=(auto_approved_by IS NOT NULL
  AND auto_approver_membership_id IS NOT NULL AND auto_approver_membership_version IS NOT NULL
  AND auto_approver_credential_id IS NOT NULL AND auto_approver_credential_kind IS NOT NULL)),
 ADD CONSTRAINT sessions_auto_approver_membership FOREIGN KEY(project_id,auto_approver_membership_id,auto_approved_by)
  REFERENCES project_memberships(project_id,id,user_id);
