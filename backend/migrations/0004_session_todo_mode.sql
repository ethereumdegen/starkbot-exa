-- Plan mode. (The live todo list is process memory only, not stored here.)
ALTER TABLE sessions
 ADD COLUMN mode text NOT NULL DEFAULT 'default' CHECK(mode IN ('default','plan'));

-- Reviewer feedback returned to the agent on resolution (plan "request changes", denials).
ALTER TABLE approvals ADD COLUMN note text CHECK(char_length(note)<=4000);
